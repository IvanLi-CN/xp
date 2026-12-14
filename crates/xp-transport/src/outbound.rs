//! Per-flow outbound transports shared by `xp-proxy` and the OpenWrt client.
//!
//! Every supported protocol exposes one entry point, [`Pool::connect`], which returns an
//! asynchronous byte stream for a caller-supplied [`Target`]. `xp-proxy` keeps its fixed-target
//! listener behavior by passing the same target for every accepted connection.

use crate::reality_tls;
use anyhow::{Result as AnyResult, anyhow, bail};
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
    hysteria2::{Client as Hysteria2Client, ClientConfig as Hysteria2ClientConfig},
    reality::RealityClientHelloConfig,
    ss2022::{
        ClientConfig as Ss2022ClientConfig, SsAddress, connect_tcp as ss2022_connect_tcp,
        decode_psk_b64,
    },
    vless::encode_tcp_request,
};

const HYSTERIA2_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const HYSTERIA2_RETRY_DELAY: Duration = Duration::from_secs(1);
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
        let host = self
            .host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&self.host);
        match host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, self.port).to_string(),
            Err(_) => format!("{host}:{}", self.port),
        }
    }

    fn ss_address(&self) -> SsAddress {
        match self.host.parse::<IpAddr>() {
            Ok(ip) => SsAddress::Ip(SocketAddr::new(ip, self.port)),
            Err(_) => SsAddress::Domain(self.host.clone(), self.port),
        }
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
    /// Binds outbound sockets to this interface. Requires `CAP_NET_RAW` on Linux and is used by
    /// the client so its own upstream traffic never re-enters the TUN device.
    pub bind_iface: Option<String>,
}

/// Errors surfaced at the library boundary.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("unresolvable target: {0}")]
    Unresolvable(String),
    #[error("connect failed: {0}")]
    Connect(String),
    #[error("authentication rejected")]
    Auth,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("transport closed")]
    Closed,
}

pub trait DuplexStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> DuplexStream for T {}

pub type Flow = Box<dyn DuplexStream>;

/// One bounded transport pool per configured upstream.
pub struct Pool {
    kind: Kind,
    options: DialOptions,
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
        let kind = match spec {
            TransportSpec::Reality(spec) => Kind::Reality(Box::new(
                RealityPool::new(*spec, options.bind_iface.clone())
                    .map_err(|error| TransportError::Connect(error.to_string()))?,
            )),
            TransportSpec::Ss2022(spec) => {
                let server_psk =
                    decode_psk_b64(&spec.server_psk).map_err(TransportError::Protocol)?;
                let user_psk = decode_psk_b64(&spec.user_psk).map_err(TransportError::Protocol)?;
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
        Ok(Self { kind, options })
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
                let stream = dial_tcp(spec.remote, self.options.bind_iface.as_deref())
                    .await
                    .map_err(|error| TransportError::Connect(error.to_string()))?;
                let session = ss2022_connect_tcp(stream, config, &target.ss_address())
                    .await
                    .map_err(|error| TransportError::Protocol(error.to_string()))?;
                Ok(Box::new(session))
            }
            Kind::Hysteria2 { spec, peer } => {
                if self.options.bind_iface.is_some() {
                    return Err(TransportError::Connect(
                        "bind_iface is not supported for hysteria2".into(),
                    ));
                }
                connect_hysteria2(spec, peer, target)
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

/// Binds the upstream socket to `iface` before connecting when one is configured.
async fn dial_tcp(remote: SocketAddr, iface: Option<&str>) -> io::Result<TcpStream> {
    let Some(iface) = iface else {
        let stream = TcpStream::connect(remote).await?;
        stream.set_nodelay(true)?;
        return Ok(stream);
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(remote),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        socket.bind_device(Some(iface.as_bytes()))?;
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
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (remote, iface);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "bind_iface requires Linux",
        ))
    }
}

#[derive(Default)]
struct Hysteria2Peer {
    client: Option<Arc<Hysteria2Client>>,
    retry_at: Option<Instant>,
}

impl Hysteria2Peer {
    async fn client(&mut self, spec: &Hysteria2Spec) -> AnyResult<Arc<Hysteria2Client>> {
        if let Some(client) = &self.client
            && !client.is_closed()
        {
            return Ok(client.clone());
        }
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            bail!("hysteria2 outbound reconnect is cooling down");
        }
        self.client = None;
        // Install a deadline before awaiting so a cancelled dial cannot cause a retry storm.
        self.retry_at = Some(Instant::now() + HYSTERIA2_RETRY_DELAY);
        let result = tokio::time::timeout(
            HYSTERIA2_DIAL_TIMEOUT,
            Hysteria2Client::connect(
                Hysteria2ClientConfig {
                    server: spec.remote,
                    server_name: spec.server_name.clone(),
                    cert_pin_sha256: spec.cert_pin_sha256.clone(),
                    allow_insecure: spec.allow_insecure,
                    self_test: false,
                    obfs_password: spec.obfs_password.clone(),
                },
                &spec.auth,
            ),
        )
        .await;
        self.retry_at = Some(Instant::now() + HYSTERIA2_RETRY_DELAY);
        let client = Arc::new(result??);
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
    target: &Target,
) -> Result<xp_proxy_core::hysteria2::Hysteria2TcpStream, TransportError> {
    let authority = target.authority();
    let mut last = None;
    for attempt in 0..2 {
        if attempt > 0 {
            let retry_at = peer.lock().await.retry_at;
            if let Some(retry_at) = retry_at {
                tokio::time::sleep_until(retry_at.into()).await;
            }
        }
        let client = match peer.lock().await.client(spec).await {
            Ok(client) => client,
            Err(error) => {
                last = Some(error.to_string());
                continue;
            }
        };
        let opened =
            tokio::time::timeout(HYSTERIA2_DIAL_TIMEOUT, client.open_tcp(&authority)).await;
        match opened {
            Ok(Ok(stream)) => return Ok(stream),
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
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.transport.active.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_one();
    }
}

struct RealityPool {
    spec: RealitySpec,
    bind_iface: Option<String>,
    public_key: [u8; 32],
    private_key: [u8; 32],
    short_id: Vec<u8>,
    transports: Mutex<Vec<Arc<Transport>>>,
    notify: Arc<Notify>,
    #[cfg(test)]
    wait_hook: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl RealityPool {
    fn new(spec: RealitySpec, bind_iface: Option<String>) -> AnyResult<Self> {
        let decode = |s: &str| -> AnyResult<[u8; 32]> {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(s)?
                .try_into()
                .map_err(|_| anyhow!("REALITY key must contain exactly 32 bytes"))
        };
        let public_key = decode(&spec.server_public_key)?;
        let private_key = decode(&spec.private_key)?;
        let short_id = hex::decode(spec.short_id.trim_start_matches("0x"))?;
        xp_proxy_core::XhttpConfig {
            path: spec.path.clone(),
            mode: "stream-one".into(),
            xmux: spec.xmux.clone(),
        }
        .validate()
        .map_err(anyhow::Error::msg)?;
        Ok(Self {
            spec,
            bind_iface,
            public_key,
            private_key,
            short_id,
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
            let transport = if let Some(transport) = available {
                Some(transport.clone())
            } else if transports.len() < self.spec.xmux.max_connections as usize {
                let dialed =
                    tokio::time::timeout(REALITY_DIAL_TIMEOUT, self.dial_transport()).await;
                let transport = Arc::new(dialed.map_err(|_| {
                    anyhow!("reality dial timed out after {:?}", REALITY_DIAL_TIMEOUT)
                })??);
                transports.push(transport.clone());
                Some(transport)
            } else {
                None
            };
            if let Some(transport) = transport {
                transport.active.fetch_add(1, Ordering::SeqCst);
                transport.requests.fetch_add(1, Ordering::SeqCst);
                return Ok(Lease {
                    transport,
                    notify: self.notify.clone(),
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
        let tcp = dial_tcp(self.spec.remote, self.bind_iface.as_deref()).await?;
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
                            std::time::Duration::from_secs(10),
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
        let lease = self.lease().await?;
        let mut sender = lease.transport.sender.clone().ready().await?;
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
        let header = encode_tcp_request(self.spec.uuid, (&target.host, target.port), &[])?;
        send_bytes(&mut send, Bytes::from(header)).await?;
        Ok(H2Flow {
            read: H2Read {
                response: Some(response),
                body: None,
                buffered: Bytes::new(),
                release: 0,
                header: [0; 2],
                header_len: 0,
            },
            write: H2Write { send },
            _lease: lease,
        })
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
}

impl H2Read {
    /// Waits for the HTTP response and installs its body exactly once.
    fn poll_response(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(response) = self.response.as_mut() else {
            return Poll::Ready(Err(io::Error::other("H2 response was already consumed")));
        };
        match Pin::new(response).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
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
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::timeout,
    };

    #[test]
    fn target_authority_brackets_ipv6_literals() {
        assert_eq!(
            Target::new("2001:db8::1", 443).authority(),
            "[2001:db8::1]:443"
        );
        assert_eq!(
            Target::new("[2001:db8::1]", 443).authority(),
            "[2001:db8::1]:443"
        );
        assert_eq!(
            Target::new("example.test", 443).authority(),
            "example.test:443"
        );
    }

    #[test]
    fn target_address_keeps_domains_resolvable_upstream() {
        assert_eq!(
            Target::new("203.0.113.9", 80).ss_address(),
            SsAddress::Ip("203.0.113.9:80".parse().unwrap())
        );
        assert_eq!(
            Target::new("example.test", 80).ss_address(),
            SsAddress::Domain("example.test".into(), 80)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn released_slots_wake_all_waiters_before_their_first_notification_poll() {
        use base64::Engine;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let pool = Arc::new(
            RealityPool::new(
                RealitySpec {
                    remote: "127.0.0.1:1".parse().unwrap(),
                    server_name: "example.test".into(),
                    server_public_key: encode(&[9; 32]),
                    private_key: encode(&[7; 32]),
                    short_id: "aaaaaaaaaaaaaaaa".into(),
                    path: "/xp-xhttp".into(),
                    uuid: uuid::Uuid::new_v4(),
                    xmux: XmuxSettings {
                        max_concurrency: 2,
                        ..Default::default()
                    },
                },
                None,
            )
            .unwrap(),
        );
        // Admission needs a live sender, but no request or remote protocol traffic.
        let (client, _peer) = tokio::io::duplex(4096);
        let (sender, connection) = h2::client::Builder::new().handshake(client).await.unwrap();
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        let transport = Arc::new(Transport {
            sender,
            active: AtomicUsize::new(2),
            requests: AtomicUsize::new(2),
            created: Instant::now(),
            dead: Arc::new(AtomicBool::new(false)),
            driver: driver.abort_handle(),
        });
        pool.transports.lock().await.push(transport.clone());
        let occupied = [0, 1].map(|_| Lease {
            transport: transport.clone(),
            notify: pool.notify.clone(),
        });
        // A blocking barrier inside an async hook can starve the runtime when both waiters land
        // on the same worker, so record arrival through a non-blocking channel instead.
        let (reached_tx, mut reached_rx) = tokio::sync::mpsc::unbounded_channel();
        *pool.wait_hook.lock().unwrap() = Some(Arc::new(move || {
            let _ = reached_tx.send(());
        }));
        let mut waiters = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let pool = pool.clone();
            waiters.spawn(async move { pool.lease().await.unwrap() });
        }
        for _ in 0..2 {
            timeout(Duration::from_secs(1), reached_rx.recv())
                .await
                .expect("both waiters must reach the wait hook")
                .expect("wait hook sender must stay alive");
        }
        drop(occupied);
        let first = timeout(Duration::from_secs(1), waiters.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let second = timeout(Duration::from_secs(1), waiters.join_next())
            .await
            .expect("both free slots must be leased while the first replacement remains active")
            .unwrap()
            .unwrap();
        assert_eq!(transport.active.load(Ordering::SeqCst), 2);
        drop((first, second));
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_completed_flow_holds_and_then_releases_its_lease() {
        let reality = read_tests::pooling(vec![vec![0, 0, 7]]).await;
        let pool = Pool {
            kind: Kind::Reality(Box::new(reality)),
            options: DialOptions::default(),
        };
        let mut flow = timeout(
            Duration::from_secs(5),
            pool.connect(&Target::new("example.test", 80)),
        )
        .await
        .expect("connect must not stall")
        .expect("connect");
        let Kind::Reality(reality) = &pool.kind else {
            unreachable!("the pool wraps one reality pool");
        };
        assert_eq!(
            reality.transports.lock().await[0]
                .active
                .load(Ordering::SeqCst),
            1,
            "an open flow must hold its lease"
        );
        flow.write_all(b"hello").await.expect("upload");
        let mut reply = [0u8; 1];
        timeout(Duration::from_secs(5), flow.read_exact(&mut reply))
            .await
            .expect("the reply must arrive")
            .expect("payload");
        assert_eq!(reply, [7]);
        drop(flow);
        let transports = reality.transports.lock().await;
        assert_eq!(
            transports.len(),
            1,
            "a completed flow must not add a transport"
        );
        assert_eq!(
            transports[0].active.load(Ordering::SeqCst),
            0,
            "a dropped flow must release its lease"
        );
    }
}
