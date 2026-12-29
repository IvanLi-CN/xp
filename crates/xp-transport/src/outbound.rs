//! Per-flow outbound transports shared by `xp-proxy` and the OpenWrt client.
//!
//! Every supported protocol exposes one entry point, [`Pool::connect`], which returns an
//! asynchronous byte stream for a caller-supplied [`Target`]. `xp-proxy` keeps its fixed-target
//! listener behavior by passing the same target for every accepted connection.

use crate::keys::{reality_material, ss2022_material};
use crate::reality_tls;
use anyhow::{Result as AnyResult, anyhow};
use bytes::{Buf, Bytes};
use std::{
    future::poll_fn,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::{Mutex, Notify},
};
use xp_proxy_core::{
    XmuxSettings,
    hysteria2::{
        Client as Hysteria2Client, ClientConfig as Hysteria2ClientConfig,
        ClientError as Hysteria2ClientError,
    },
    reality::RealityClientHelloConfig,
    socket_protect::{InterfaceSocketProtector, SocketProtector},
    ss2022::{ClientConfig as Ss2022ClientConfig, SsAddress, connect_tcp as ss2022_connect_tcp},
    vless::encode_tcp_request,
};

const HYSTERIA2_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const HYSTERIA2_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Bounds one plain upstream TCP dial plus its protocol handshake. Nothing above this layer
/// retries a SYN that the kernel would keep pending for minutes.
const TCP_DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounds one REALITY upstream dial. `lease` holds the pool lock across it, so a blackholed
/// upstream must fail instead of parking every other flow behind the kernel SYN budget.
const REALITY_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// One destination the caller wants to reach through the configured upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
}

impl Target {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    /// Host and port formatted for protocols that carry a SOCKS5-style authority.
    fn authority(&self) -> String {
        let host = self.bare_host();
        match host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, self.port).to_string(),
            Err(_) => format!("{host}:{}", self.port),
        }
    }

    fn ss_address(&self) -> SsAddress {
        // A share link or a subscription may spell IPv6 as `[::1]`; the SOCKS5 authority and
        // the SS2022 header both want the bare literal.
        let host = self.bare_host();
        match host.parse::<IpAddr>() {
            Ok(ip) => SsAddress::Ip(SocketAddr::new(ip, self.port)),
            Err(_) => SsAddress::Domain(host.to_owned(), self.port),
        }
    }

    /// The host without the brackets an IPv6 literal may have been written with.
    fn bare_host(&self) -> &str {
        self.host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&self.host)
    }
}

/// REALITY + XHTTP/H2 upstream parameters.
#[derive(Debug, Clone)]
pub struct RealitySpec {
    pub remote: SocketAddr,
    pub server_name: String,
    pub server_public_key: String,
    pub private_key: String,
    pub short_id: String,
    pub path: String,
    pub uuid: uuid::Uuid,
    pub xmux: XmuxSettings,
}

/// Shadowsocks 2022 upstream parameters. Keys are base64 standard encoding.
#[derive(Debug, Clone)]
pub struct Ss2022Spec {
    pub remote: SocketAddr,
    pub server_psk: String,
    pub user_psk: String,
}

/// Hysteria2 upstream parameters.
#[derive(Debug, Clone)]
pub struct Hysteria2Spec {
    pub remote: SocketAddr,
    pub server_name: String,
    pub auth: String,
    pub cert_pin_sha256: Option<String>,
    pub obfs_password: Option<String>,
    pub allow_insecure: bool,
}

/// Closed set of supported upstreams.
#[derive(Debug, Clone)]
pub enum TransportSpec {
    Reality(Box<RealitySpec>),
    Ss2022(Ss2022Spec),
    Hysteria2(Hysteria2Spec),
}

/// Options that apply to every dial the pool makes.
#[derive(Debug, Clone, Default)]
pub struct DialOptions {
    /// Binds outbound sockets to this interface (legacy helper mapped to
    /// [`InterfaceSocketProtector`]).
    pub bind_iface: Option<String>,
    /// Explicit cross-platform outbound socket protector (takes precedence over `bind_iface`).
    pub protector: Option<Arc<dyn SocketProtector>>,
}

impl DialOptions {
    pub fn effective_protector(&self) -> io::Result<Option<Arc<dyn SocketProtector>>> {
        if let Some(protector) = &self.protector {
            return Ok(Some(Arc::clone(protector)));
        }
        match self.bind_iface.as_deref() {
            Some(iface) => Ok(Some(Arc::new(InterfaceSocketProtector::new(iface)?))),
            None => Ok(None),
        }
    }
}

/// Errors surfaced at the library boundary.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("authentication rejected")]
    Auth,
    #[error("protocol error: {0}")]
    Protocol(String),
}

pub trait DuplexStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> DuplexStream for T {}

pub type Flow = Box<dyn DuplexStream>;

/// One bounded transport pool per configured upstream.
pub struct Pool {
    kind: Kind,
    protector: Option<Arc<dyn SocketProtector>>,
}

enum Kind {
    Reality(Box<RealityPool>),
    Ss2022 {
        spec: Ss2022Spec,
        config: Ss2022ClientConfig,
    },
    Hysteria2 {
        spec: Hysteria2Spec,
        peer: Mutex<Hysteria2Peer>,
    },
}

impl Pool {
    pub fn new(spec: TransportSpec, options: DialOptions) -> Result<Self, TransportError> {
        let protector = options
            .effective_protector()
            .map_err(|error| TransportError::Connect(error.to_string()))?;
        let kind = match spec {
            TransportSpec::Reality(spec) => Kind::Reality(Box::new(
                RealityPool::new(*spec, protector.clone())
                    .map_err(|error| TransportError::Connect(error.to_string()))?,
            )),
            TransportSpec::Ss2022(spec) => {
                let (server_psk, user_psk) = ss2022_material(&spec.server_psk, &spec.user_psk)
                    .map_err(TransportError::Protocol)?;
                Kind::Ss2022 {
                    spec,
                    config: Ss2022ClientConfig {
                        server_psk,
                        user_psk,
                    },
                }
            }
            TransportSpec::Hysteria2(spec) => Kind::Hysteria2 {
                spec,
                peer: Mutex::new(Hysteria2Peer::default()),
            },
        };
        Ok(Self { kind, protector })
    }

    /// Opens one flow to `target`, sharing the pool's transport where the protocol allows it.
    pub async fn connect(&self, target: &Target) -> Result<Flow, TransportError> {
        match &self.kind {
            Kind::Reality(pool) => pool
                .connect(target)
                .await
                .map(|flow| Box::new(flow) as Flow)
                .map_err(|error| TransportError::Connect(error.to_string())),
            Kind::Ss2022 { spec, config } => {
                let stream = tokio::time::timeout(
                    TCP_DIAL_TIMEOUT,
                    dial_tcp(spec.remote, self.protector.as_deref()),
                )
                .await
                .map_err(|_| TransportError::Connect("ss2022 dial timed out".into()))?
                .map_err(|error| TransportError::Connect(error.to_string()))?;
                let session = tokio::time::timeout(
                    TCP_DIAL_TIMEOUT,
                    ss2022_connect_tcp(stream, config, &target.ss_address()),
                )
                .await
                .map_err(|_| TransportError::Connect("ss2022 handshake timed out".into()))?
                .map_err(|error| TransportError::Protocol(error.to_string()))?;
                Ok(Box::new(session))
            }
            Kind::Hysteria2 { spec, peer } => {
                connect_hysteria2(spec, peer, self.protector.as_ref(), target)
                    .await
                    .map(|stream| Box::new(stream) as Flow)
            }
        }
    }

    /// Copies one accepted connection to `target` until both halves finish.
    pub async fn relay(&self, mut local: TcpStream, target: &Target) -> Result<(), TransportError> {
        let mut flow = self.connect(target).await?;
        tokio::io::copy_bidirectional(&mut local, &mut flow)
            .await
            .map_err(|error| TransportError::Connect(error.to_string()))?;
        Ok(())
    }
}

/// Protects the upstream socket before connecting when a protector is configured.
async fn dial_tcp(
    remote: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<TcpStream> {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(20))
        .with_interval(Duration::from_secs(10));
    let Some(protector) = protector else {
        let stream = TcpStream::connect(remote).await?;
        let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&keepalive);
        stream.set_nodelay(true)?;
        return Ok(stream);
    };
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(remote),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    let _ = socket.set_tcp_keepalive(&keepalive);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        protector.protect_fd(socket.as_raw_fd(), remote.is_ipv6())?;
    }
    #[cfg(not(unix))]
    protector.protect_none()?;
    socket.set_nonblocking(true)?;
    match socket.connect(&remote.into()) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(libc::EINPROGRESS) => {}
        Err(error) => return Err(error),
    }
    let stream = TcpStream::from_std(socket.into())?;
    stream.writable().await?;
    if let Some(error) = stream.take_error()? {
        return Err(error);
    }
    stream.set_nodelay(true)?;
    Ok(stream)
}

#[derive(Default)]
struct Hysteria2Peer {
    client: Option<Arc<Hysteria2Client>>,
    retry_at: Option<Instant>,
}

impl Hysteria2Peer {
    /// The shared client, or the reason a new one could not be built.
    ///
    /// The error is classified rather than flattened into a string: a rejected credential is
    /// permanent and a caller must not retry it like a flaky dial.
    async fn client(
        &mut self,
        spec: &Hysteria2Spec,
        protector: Option<Arc<dyn SocketProtector>>,
    ) -> Result<Arc<Hysteria2Client>, TransportError> {
        if let Some(client) = &self.client
            && !client.is_closed()
        {
            return Ok(client.clone());
        }
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return Err(TransportError::Connect(
                "hysteria2 outbound reconnect is cooling down".into(),
            ));
        }
        self.client = None;
        // Install a deadline before awaiting so a cancelled dial cannot cause a retry storm.
        self.retry_at = Some(Instant::now() + HYSTERIA2_RETRY_DELAY);
        let result = tokio::time::timeout(
            HYSTERIA2_DIAL_TIMEOUT,
            Hysteria2Client::connect_with_protector(
                Hysteria2ClientConfig {
                    server: spec.remote,
                    server_name: spec.server_name.clone(),
                    cert_pin_sha256: spec.cert_pin_sha256.clone(),
                    allow_insecure: spec.allow_insecure,
                    self_test: false,
                    obfs_password: spec.obfs_password.clone(),
                },
                &spec.auth,
                protector.as_deref(),
            ),
        )
        .await;
        self.retry_at = Some(Instant::now() + HYSTERIA2_RETRY_DELAY);
        let client = match result {
            Ok(Ok(client)) => Arc::new(client),
            Ok(Err(Hysteria2ClientError::AuthRejected)) => return Err(TransportError::Auth),
            Ok(Err(error)) => return Err(TransportError::Connect(error.to_string())),
            Err(_) => return Err(TransportError::Connect("hysteria2 dial timed out".into())),
        };
        self.retry_at = None;
        self.client = Some(client.clone());
        Ok(client)
    }

    fn discard(&mut self, client: &Arc<Hysteria2Client>) {
        if self
            .client
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, client))
        {
            self.client = None;
            self.retry_at = Some(Instant::now() + HYSTERIA2_RETRY_DELAY);
        }
    }
}

async fn connect_hysteria2(
    spec: &Hysteria2Spec,
    peer: &Mutex<Hysteria2Peer>,
    protector: Option<&Arc<dyn SocketProtector>>,
    target: &Target,
) -> Result<Hysteria2Flow, TransportError> {
    let authority = target.authority();
    let mut last = None;
    for attempt in 0..2 {
        if attempt > 0 {
            let retry_at = peer.lock().await.retry_at;
            if let Some(retry_at) = retry_at {
                tokio::time::sleep_until(retry_at.into()).await;
            }
        }
        let client = match peer.lock().await.client(spec, protector.cloned()).await {
            Ok(client) => client,
            // A rejected credential is not a transport failure: retrying it turns an
            // operator's mistake into an endless reconnect instead of a clear answer.
            Err(TransportError::Auth) => return Err(TransportError::Auth),
            Err(error) => {
                last = Some(error.to_string());
                continue;
            }
        };
        let opened =
            tokio::time::timeout(HYSTERIA2_DIAL_TIMEOUT, client.open_tcp(&authority)).await;
        match opened {
            Ok(Ok(stream)) => {
                return Ok(Hysteria2Flow {
                    _client: client,
                    stream,
                });
            }
            Ok(Err(Hysteria2ClientError::TcpRejected(message))) => {
                // The peer answered over a healthy connection: the target is what failed, so
                // the shared client and every other flow riding it stay up.
                return Err(TransportError::Connect(format!(
                    "target rejected: {message}"
                )));
            }
            Ok(Err(Hysteria2ClientError::AuthRejected)) => {
                peer.lock().await.discard(&client);
                return Err(TransportError::Auth);
            }
            Ok(Err(error)) => {
                peer.lock().await.discard(&client);
                last = Some(error.to_string());
            }
            Err(_) => {
                peer.lock().await.discard(&client);
                last = Some("hysteria2 open timed out".into());
            }
        }
    }
    Err(TransportError::Connect(
        last.unwrap_or_else(|| "hysteria2 open failed".into()),
    ))
}

/// One hysteria2 flow, holding its shared client for as long as the flow lives.
///
/// The quinn connection belongs to `Hysteria2Client`: dropping the last `Arc` closes it
/// and every stream opened on it. A flow that only borrowed the pool's handle would be
/// reset whenever a new generation replaced the pool, so it keeps its own reference.
struct Hysteria2Flow {
    _client: Arc<Hysteria2Client>,
    stream: xp_proxy_core::hysteria2::Hysteria2TcpStream,
}

impl AsyncRead for Hysteria2Flow {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Hysteria2Flow {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

struct Transport {
    sender: h2::client::SendRequest<Bytes>,
    active: AtomicUsize,
    requests: AtomicUsize,
    created: Instant,
    dead: Arc<AtomicBool>,
    driver: tokio::task::AbortHandle,
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.driver.abort();
    }
}
struct Lease {
    transport: Arc<Transport>,
    notify: Arc<Notify>,
    reused: bool,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.transport.active.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_one();
    }
}

struct RealityPool {
    spec: RealitySpec,
    protector: Option<Arc<dyn SocketProtector>>,
    public_key: [u8; 32],
    private_key: [u8; 32],
    short_id: Vec<u8>,
    transports: Mutex<Vec<Arc<Transport>>>,
    notify: Arc<Notify>,
    #[cfg(test)]
    wait_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl RealityPool {
    fn new(spec: RealitySpec, protector: Option<Arc<dyn SocketProtector>>) -> AnyResult<Self> {
        let material = reality_material(&spec.server_public_key, &spec.private_key, &spec.short_id)
            .map_err(|error| anyhow!("{error}"))?;
        xp_proxy_core::XhttpConfig {
            path: spec.path.clone(),
            mode: "stream-one".into(),
            xmux: spec.xmux.clone(),
        }
        .validate()
        .map_err(anyhow::Error::msg)?;
        Ok(Self {
            spec,
            protector,
            public_key: material.public_key,
            private_key: material.private_key,
            short_id: material.short_id,
            transports: Mutex::new(Vec::new()),
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            wait_hook: std::sync::Mutex::new(None),
        })
    }

    fn reusable(&self, transport: &Transport) -> bool {
        let settings = &self.spec.xmux;
        let requests = transport.requests.load(Ordering::SeqCst);
        !transport.dead.load(Ordering::SeqCst)
            && (settings.h_max_request_times == 0
                || requests < settings.h_max_request_times as usize)
            && (settings.c_max_reuse_times == 0 || requests < settings.c_max_reuse_times as usize)
            && (settings.h_max_reusable_secs == 0
                || transport.created.elapsed().as_secs() < settings.h_max_reusable_secs as u64)
    }

    async fn lease(&self) -> AnyResult<Lease> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before checking capacity: releases can precede our first poll.
            notified.as_mut().enable();
            let mut transports = self.transports.lock().await;
            transports.retain(|t| self.reusable(t) || t.active.load(Ordering::SeqCst) != 0);
            let limit = self.spec.xmux.max_concurrency as usize;
            let available = transports.iter().find(|t| {
                self.reusable(t) && (limit == 0 || t.active.load(Ordering::SeqCst) < limit)
            });
            let (transport, reused) = if let Some(transport) = available {
                (Some(transport.clone()), true)
            } else if transports.len() < self.spec.xmux.max_connections as usize {
                let dialed =
                    tokio::time::timeout(REALITY_DIAL_TIMEOUT, self.dial_transport()).await;
                let transport = match dialed {
                    Ok(Ok(transport)) => Arc::new(transport),
                    Ok(Err(error)) => {
                        // The exhausted transport was pruned above, so this loop is the only
                        // notify source left: hand the freed slot to the next waiter rather
                        // than leaving it parked forever.
                        self.notify.notify_one();
                        return Err(error);
                    }
                    Err(_) => {
                        self.notify.notify_one();
                        return Err(anyhow!(
                            "reality dial timed out after {:?}",
                            REALITY_DIAL_TIMEOUT
                        ));
                    }
                };
                transports.push(transport.clone());
                (Some(transport), false)
            } else {
                (None, false)
            };
            if let Some(transport) = transport {
                transport.active.fetch_add(1, Ordering::SeqCst);
                transport.requests.fetch_add(1, Ordering::SeqCst);
                return Ok(Lease {
                    transport,
                    notify: self.notify.clone(),
                    reused,
                });
            }
            drop(transports);
            #[cfg(test)]
            {
                let hook = self.wait_hook.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }
            notified.await;
        }
    }

    async fn dial_transport(&self) -> AnyResult<Transport> {
        let tcp = dial_tcp(self.spec.remote, self.protector.as_deref()).await?;
        let tls = reality_tls::connect(
            tcp,
            RealityClientHelloConfig {
                server_name: self.spec.server_name.clone(),
                server_public_key: self.public_key,
                short_id: self.short_id.clone(),
                unix_seconds: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as u32,
                version: [1, 8, 0, 0],
                alpn: vec!["h2".into()],
            },
            self.private_key,
        )
        .await?;
        let (sender, mut connection) = h2::client::Builder::new()
            .initial_window_size(256 * 1024)
            .initial_connection_window_size(1024 * 1024)
            .handshake(tls)
            .await?;
        let dead = Arc::new(AtomicBool::new(false));
        let driver_dead = dead.clone();
        let notify = self.notify.clone();
        let period = self.spec.xmux.h_keep_alive_period;
        let mut ping = if period > 0 {
            connection.ping_pong()
        } else {
            None
        };
        let driver = tokio::spawn(async move {
            let heartbeat = async move {
                if let Some(ref mut ping) = ping {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(period as u64)).await;
                        tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            ping.ping(h2::Ping::opaque()),
                        )
                        .await??;
                    }
                } else {
                    std::future::pending::<()>().await;
                }
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            };
            tokio::select! { _ = &mut connection => {}, _ = heartbeat => {} }
            driver_dead.store(true, Ordering::SeqCst);
            notify.notify_one();
        })
        .abort_handle();
        Ok(Transport {
            sender,
            active: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
            created: Instant::now(),
            dead,
            driver,
        })
    }

    async fn connect(&self, target: &Target) -> AnyResult<H2Flow> {
        for attempt in 0..2 {
            let lease = self.lease().await?;
            match self.try_open_h2_stream(&lease, target).await {
                Ok((response, send)) => {
                    let dead = lease.transport.dead.clone();
                    let notify = self.notify.clone();
                    return Ok(H2Flow {
                        read: H2Read {
                            response: Some(response),
                            body: None,
                            buffered: Bytes::new(),
                            release: 0,
                            header: [0; 2],
                            header_len: 0,
                            dead,
                            notify,
                        },
                        write: H2Write { send },
                        _lease: lease,
                    });
                }
                Err(error) => {
                    lease.transport.dead.store(true, Ordering::SeqCst);
                    self.notify.notify_one();
                    if attempt == 0 && lease.reused {
                        drop(lease);
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        Err(anyhow!("reality connect failed after retry"))
    }

    async fn try_open_h2_stream(
        &self,
        lease: &Lease,
        target: &Target,
    ) -> AnyResult<(h2::client::ResponseFuture, h2::SendStream<Bytes>)> {
        let mut sender =
            tokio::time::timeout(REALITY_DIAL_TIMEOUT, lease.transport.sender.clone().ready())
                .await
                .map_err(|_| anyhow!("h2 sender ready timed out"))??;
        let uri = format!(
            "https://{}{}/?x_padding={}",
            self.spec.server_name,
            self.spec.path.trim_end_matches('/'),
            "x".repeat(100)
        );
        let request = http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/octet-stream")
            .body(())?;
        let (response, mut send) = sender.send_request(request, false)?;
        let header = encode_tcp_request(self.spec.uuid, (target.bare_host(), target.port), &[])?;
        tokio::time::timeout(
            REALITY_DIAL_TIMEOUT,
            send_bytes(&mut send, Bytes::from(header)),
        )
        .await
        .map_err(|_| anyhow!("h2 header upload timed out"))??;
        Ok((response, send))
    }
}

async fn send_bytes(send: &mut h2::SendStream<Bytes>, mut data: Bytes) -> AnyResult<()> {
    while !data.is_empty() {
        send.reserve_capacity(data.len());
        let capacity = poll_fn(|cx| send.poll_capacity(cx))
            .await
            .ok_or_else(|| anyhow!("H2 stream closed"))??;
        if capacity == 0 {
            continue;
        }
        let chunk = data.split_to(capacity.min(data.len()));
        send.send_data(chunk, false)?;
    }
    Ok(())
}

/// One multiplexed H2 request/response pair exposed as a byte stream.
struct H2Flow {
    read: H2Read,
    write: H2Write,
    _lease: Lease,
}

struct H2Read {
    /// Resolved on the first read so a request can upload before the peer answers.
    response: Option<h2::client::ResponseFuture>,
    body: Option<h2::RecvStream>,
    buffered: Bytes,
    release: usize,
    /// VLESS response header, consumed before any payload is exposed.
    header: [u8; 2],
    header_len: usize,
    dead: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl H2Read {
    fn check_h2_conn_error(&self, error: &h2::Error) {
        if error.is_go_away() || error.is_io() {
            self.dead.store(true, Ordering::SeqCst);
            self.notify.notify_one();
        }
    }

    /// Waits for the HTTP response and installs its body exactly once.
    fn poll_response(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(response) = self.response.as_mut() else {
            return Poll::Ready(Err(io::Error::other("H2 response was already consumed")));
        };
        match Pin::new(response).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
                self.check_h2_conn_error(&error);
                self.response = None;
                Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error)))
            }
            Poll::Ready(Ok(response)) => {
                self.response = None;
                if !response.status().is_success() {
                    return Poll::Ready(Err(io::Error::other(format!(
                        "remote XHTTP request returned {}",
                        response.status()
                    ))));
                }
                self.body = Some(response.into_body());
                Poll::Ready(Ok(()))
            }
        }
    }

    /// Consumes and validates the two-byte VLESS response header.
    fn poll_header(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.header_len < 2 {
            let Some(body) = self.body.as_mut() else {
                return Poll::Ready(Err(io::Error::other("H2 body missing before the header")));
            };
            match body.poll_data(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated VLESS response header",
                    )));
                }
                Poll::Ready(Some(Err(error))) => {
                    self.check_h2_conn_error(&error);
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error)));
                }
                Poll::Ready(Some(Ok(mut chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let mut consumed = 0;
                    while self.header_len < 2 && !chunk.is_empty() {
                        self.header[self.header_len] = chunk[0];
                        self.header_len += 1;
                        chunk.advance(1);
                        consumed += 1;
                    }
                    if consumed > 0 {
                        body.flow_control()
                            .release_capacity(consumed)
                            .map_err(io::Error::other)?;
                    }
                    if !chunk.is_empty() {
                        self.buffered = chunk;
                    }
                }
            }
        }
        if self.header != [0, 0] {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid VLESS response header",
            )));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for H2Read {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.body.is_none() {
            match this.poll_response(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        if this.header_len < 2 {
            match this.poll_header(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        let H2Read {
            body,
            buffered,
            release,
            dead,
            notify,
            ..
        } = this;
        let body = body.as_mut().expect("the body is installed before payload");
        loop {
            if !buffered.is_empty() {
                let take = buf.remaining().min(buffered.len());
                buf.put_slice(&buffered[..take]);
                buffered.advance(take);
                *release += take;
                if buffered.is_empty() {
                    let released = std::mem::take(release);
                    body.flow_control()
                        .release_capacity(released)
                        .map_err(io::Error::other)?;
                }
                return Poll::Ready(Ok(()));
            }
            match body.poll_data(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(error))) => {
                    if error.is_go_away() || error.is_io() {
                        dead.store(true, Ordering::SeqCst);
                        notify.notify_one();
                    }
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    *buffered = chunk;
                }
            }
        }
    }
}

struct H2Write {
    send: h2::SendStream<Bytes>,
}

impl AsyncWrite for H2Write {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        this.send.reserve_capacity(buf.len());
        match this.send.poll_capacity(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "h2 stream closed",
            ))),
            Poll::Ready(Some(Err(error))) => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, error)))
            }
            Poll::Ready(Some(Ok(capacity))) => {
                let take = capacity.min(buf.len());
                if take == 0 {
                    return Poll::Pending;
                }
                this.send
                    .send_data(Bytes::copy_from_slice(&buf[..take]), false)
                    .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
                Poll::Ready(Ok(take))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.send
            .send_data(Bytes::new(), true)
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for H2Flow {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().read).poll_read(cx, buf)
    }
}

impl AsyncWrite for H2Flow {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().write).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().write).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[path = "outbound_read_tests.rs"]
mod read_tests;

#[cfg(test)]
#[path = "outbound_tests.rs"]
mod tests;
