//! Per-flow outbound transports shared by `xp-proxy` and the OpenWrt client.
//!
//! Every supported protocol exposes one entry point, [`Pool::connect`], which returns an
//! asynchronous byte stream for a caller-supplied [`Target`]. `xp-proxy` keeps its fixed-target
//! listener behavior by passing the same target for every accepted connection.

use crate::keys::ss2022_material;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::Mutex,
};
use xp_proxy_core::{
    XmuxSettings,
    hysteria2::{
        Client as Hysteria2Client, ClientConfig as Hysteria2ClientConfig,
        ClientError as Hysteria2ClientError,
    },
    socket_protect::{InterfaceSocketProtector, SocketProtector},
    ss2022::{ClientConfig as Ss2022ClientConfig, SsAddress, connect_tcp as ss2022_connect_tcp},
};

#[path = "reality_pool.rs"]
mod reality_pool;
use reality_pool::RealityPool;
#[cfg(test)]
use reality_pool::{H2Flow, H2Read, Lease, Transport, spawn_h2_driver};

const HYSTERIA2_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const HYSTERIA2_RETRY_DELAY: Duration = Duration::from_secs(1);
/// Bounds one plain upstream TCP dial plus its protocol handshake. Nothing above this layer
/// retries a SYN that the kernel would keep pending for minutes.
const TCP_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Boxed future returned by [`StreamDialer::dial`].
pub type DialFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = Result<Flow, TransportError>> + Send + 'a>>;

/// Provides a pre-connected byte stream for TCP upstream chaining (`dialer-proxy`).
pub trait StreamDialer: Send + Sync + std::fmt::Debug {
    fn dial(&self, target: Target) -> DialFuture<'_>;
}

/// Options that apply to every dial the pool makes.
#[derive(Debug, Clone, Default)]
pub struct DialOptions {
    /// Binds outbound sockets to this interface (legacy helper mapped to
    /// [`InterfaceSocketProtector`]).
    pub bind_iface: Option<String>,
    /// Explicit cross-platform outbound socket protector (takes precedence over `bind_iface`).
    pub protector: Option<Arc<dyn SocketProtector>>,
    /// Optional upstream dialer used to tunnel TCP transports through another proxy hop.
    pub dialer: Option<Arc<dyn StreamDialer>>,
    /// Logical destination passed to `dialer` (preserves hostnames for remote resolution).
    pub dial_target: Option<Target>,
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
    #[error("target rejected: {0}")]
    TargetRejected(String),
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
        dialer: Option<Arc<dyn StreamDialer>>,
        dial_target: Option<Target>,
    },
    Hysteria2 {
        spec: Hysteria2Spec,
        peer: Mutex<Hysteria2Peer>,
        reset_epoch: Arc<AtomicU64>,
    },
}

impl Pool {
    pub fn new(spec: TransportSpec, options: DialOptions) -> Result<Self, TransportError> {
        let protector = options
            .effective_protector()
            .map_err(|error| TransportError::Connect(error.to_string()))?;
        let DialOptions {
            dialer,
            dial_target,
            ..
        } = options;
        let kind = match spec {
            TransportSpec::Reality(spec) => Kind::Reality(Box::new(
                RealityPool::new(*spec, protector.clone())
                    .map_err(|error| TransportError::Connect(error.to_string()))?
                    .with_dialer(dialer, dial_target),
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
                    dialer,
                    dial_target,
                }
            }
            TransportSpec::Hysteria2(spec) => {
                if dialer.is_some() {
                    return Err(TransportError::Protocol(
                        "hysteria2 does not support dialer-proxy TCP chaining".into(),
                    ));
                }
                Kind::Hysteria2 {
                    spec,
                    peer: Mutex::new(Hysteria2Peer::default()),
                    reset_epoch: Arc::new(AtomicU64::new(0)),
                }
            }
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
            Kind::Ss2022 {
                spec,
                config,
                dialer,
                dial_target,
            } => {
                let stream: Flow = if let Some(dialer) = dialer {
                    let hop_target = dial_target.clone().unwrap_or_else(|| {
                        Target::new(spec.remote.ip().to_string(), spec.remote.port())
                    });
                    tokio::time::timeout(TCP_DIAL_TIMEOUT, dialer.dial(hop_target))
                        .await
                        .map_err(|_| {
                            TransportError::Connect("ss2022 dialer-proxy timed out".into())
                        })??
                } else {
                    Box::new(
                        tokio::time::timeout(
                            TCP_DIAL_TIMEOUT,
                            dial_tcp(spec.remote, self.protector.as_deref()),
                        )
                        .await
                        .map_err(|_| TransportError::Connect("ss2022 dial timed out".into()))?
                        .map_err(|error| TransportError::Connect(error.to_string()))?,
                    )
                };
                let session = tokio::time::timeout(
                    TCP_DIAL_TIMEOUT,
                    ss2022_connect_tcp(stream, config, &target.ss_address()),
                )
                .await
                .map_err(|_| TransportError::Connect("ss2022 handshake timed out".into()))?
                .map_err(|error| TransportError::Protocol(error.to_string()))?;
                Ok(Box::new(session))
            }
            Kind::Hysteria2 {
                spec,
                peer,
                reset_epoch,
            } => connect_hysteria2(spec, peer, reset_epoch, self.protector.as_ref(), target)
                .await
                .map(|stream| Box::new(stream) as Flow),
        }
    }

    /// Evicts cached transports and reconnect cooldowns after wakeup or network change.
    pub async fn reset(&self) {
        match &self.kind {
            Kind::Reality(pool) => pool.reset().await,
            Kind::Ss2022 { .. } => {}
            Kind::Hysteria2 {
                peer, reset_epoch, ..
            } => {
                let epoch = reset_epoch.fetch_add(1, Ordering::SeqCst) + 1;
                if let Ok(mut guard) = peer.try_lock() {
                    guard.sync_reset(epoch);
                }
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
    applied_reset_epoch: u64,
}

impl Hysteria2Peer {
    fn sync_reset(&mut self, epoch: u64) {
        if self.applied_reset_epoch != epoch {
            self.client = None;
            self.retry_at = None;
            self.applied_reset_epoch = epoch;
        }
    }

    /// The shared client, or the reason a new one could not be built.
    ///
    /// The error is classified rather than flattened into a string: a rejected credential is
    /// permanent and a caller must not retry it like a flaky dial.
    async fn client(
        &mut self,
        spec: &Hysteria2Spec,
        protector: Option<Arc<dyn SocketProtector>>,
        reset_epoch: &AtomicU64,
    ) -> Result<Arc<Hysteria2Client>, TransportError> {
        let dial_epoch = reset_epoch.load(Ordering::SeqCst);
        self.sync_reset(dial_epoch);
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
        let after_epoch = reset_epoch.load(Ordering::SeqCst);
        if after_epoch != dial_epoch {
            self.sync_reset(after_epoch);
            return Err(TransportError::Connect(
                "hysteria2 dial interrupted by pool reset".into(),
            ));
        }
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
    reset_epoch: &AtomicU64,
    protector: Option<&Arc<dyn SocketProtector>>,
    target: &Target,
) -> Result<Hysteria2Flow, TransportError> {
    let authority = target.authority();
    let mut last = None;
    for attempt in 0..2 {
        if attempt > 0 {
            let retry_at = {
                let mut guard = peer.lock().await;
                guard.sync_reset(reset_epoch.load(Ordering::SeqCst));
                guard.retry_at
            };
            if let Some(retry_at) = retry_at {
                tokio::time::sleep_until(retry_at.into()).await;
            }
        }
        let client = match peer
            .lock()
            .await
            .client(spec, protector.cloned(), reset_epoch)
            .await
        {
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
                // Tunnel is healthy; only the destination failed.
                return Err(TransportError::TargetRejected(message));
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

#[cfg(test)]
#[path = "outbound_read_tests.rs"]
mod read_tests;

#[cfg(test)]
#[path = "outbound_tests.rs"]
mod tests;
