//! Loopback mixed HTTP/1.1 + SOCKS5 proxy ingress sharing `Dispatcher` and `Metrics`.

use crate::dispatch::Dispatcher;
use crate::dns::Resolver;
use crate::metrics::Metrics;
use crate::routing::{FlowContext, ResolvedTarget};
use crate::vlan::tcp_dial::VlanDirectDialer;
use anyhow::{Context, Result, ensure};
use arc_swap::{ArcSwap, ArcSwapOption};
use ipnet::IpNet;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use xp_transport::Target;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const COPY_BUF_BYTES: usize = 16 * 1024;

/// Running loopback mixed proxy handle.
pub struct LocalProxyHandle {
    addr: SocketAddr,
    stop_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl LocalProxyHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn shutdown(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.task.await;
    }
}

/// Live list of Virtual LAN CIDRs (both mounted and local-overlap-suspended) that bypass
/// routing rules and `SocketProtector` with zero extra DNS lookups.
pub type VlanPriorityCidrs = Arc<ArcSwap<Vec<IpNet>>>;

/// Creates an empty shared [`VlanPriorityCidrs`] slot.
pub fn empty_vlan_priority_cidrs() -> VlanPriorityCidrs {
    Arc::new(ArcSwap::from_pointee(Vec::new()))
}

/// Shared wrapper allowing lock-free replacement of an optional [`VlanDirectDialer`].
#[derive(Clone)]
pub struct SharedVlanDialer(pub Arc<dyn VlanDirectDialer>);

impl std::fmt::Debug for SharedVlanDialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedVlanDialer").finish()
    }
}

/// Live optional userspace TCP dialer used when the app itself is excluded from `tun0`.
pub type VlanDialerSlot = Arc<ArcSwapOption<SharedVlanDialer>>;

/// Creates an empty shared [`VlanDialerSlot`].
pub fn empty_vlan_dialer_slot() -> VlanDialerSlot {
    Arc::new(ArcSwapOption::empty())
}

/// Shared routing, DNS, metrics, and Virtual LAN dependencies of a local proxy listener.
#[derive(Clone)]
pub struct LocalProxyContext {
    pub dispatcher: Arc<Dispatcher>,
    pub resolver: Arc<Resolver>,
    pub metrics: Arc<Metrics>,
    pub vlan_cidrs: VlanPriorityCidrs,
    pub vlan_dialer: VlanDialerSlot,
}

/// Binds a loopback-only mixed proxy listener and spawns its accept loop.
pub async fn spawn(
    listen: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
) -> Result<LocalProxyHandle> {
    spawn_with_vlan_cidrs(
        listen,
        dispatcher,
        resolver,
        metrics,
        empty_vlan_priority_cidrs(),
    )
    .await
}

/// Binds a loopback-only mixed proxy listener sharing live Virtual LAN priority CIDRs.
pub async fn spawn_with_vlan_cidrs(
    listen: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
) -> Result<LocalProxyHandle> {
    spawn_with_vlan_dialer(
        listen,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        empty_vlan_dialer_slot(),
    )
    .await
}

/// Binds a loopback-only mixed proxy listener with priority CIDRs and optional TCP dialer.
pub async fn spawn_with_vlan_dialer(
    listen: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> Result<LocalProxyHandle> {
    spawn_mixed_proxy(
        listen,
        false,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        vlan_dialer,
    )
    .await
}

/// Binds the system proxy mixed listener, optionally sharing it on the LAN.
pub async fn spawn_system_proxy_with_vlan_dialer(
    listen: SocketAddr,
    allow_lan: bool,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> Result<LocalProxyHandle> {
    spawn_mixed_proxy(
        listen,
        allow_lan,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        vlan_dialer,
    )
    .await
}

async fn spawn_mixed_proxy(
    listen: SocketAddr,
    allow_lan: bool,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> Result<LocalProxyHandle> {
    if allow_lan {
        ensure!(
            listen.ip().is_unspecified(),
            "local proxy listen {listen} must be unspecified for LAN sharing"
        );
    } else {
        ensure!(
            listen.ip().is_loopback(),
            "local proxy listen {listen} must be a loopback address"
        );
    }
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("bind local proxy {listen}"))?;
    let addr = listener.local_addr().context("local proxy local_addr")?;
    Ok(spawn_tokio_listener(
        listener,
        addr,
        LocalProxyContext {
            dispatcher,
            resolver,
            metrics,
            vlan_cidrs,
            vlan_dialer,
        },
        allow_lan,
        None,
    ))
}

/// Binds a listener for one local inbound entry, optionally sharing it on the LAN.
pub async fn spawn_local_inbound(
    listen: SocketAddr,
    allow_lan: bool,
    pinned: crate::routing::PolicyTarget,
    context: LocalProxyContext,
) -> Result<LocalProxyHandle> {
    if allow_lan {
        ensure!(
            listen.ip().is_unspecified(),
            "local inbound listen {listen} must be unspecified for LAN sharing"
        );
    } else {
        ensure!(
            listen.ip().is_loopback(),
            "local inbound listen {listen} must be a loopback address"
        );
    }
    let listener = crate::local_inbounds::bind_listener(listen)?;
    let listener = TcpListener::from_std(listener).context("register local inbound listener")?;
    let addr = listener.local_addr().context("local inbound local_addr")?;
    Ok(spawn_tokio_listener(
        listener,
        addr,
        context,
        allow_lan,
        Some(pinned),
    ))
}

/// Adopts an already-bound loopback-only listener and spawns its accept loop.
pub fn spawn_with_listener(
    std_listener: std::net::TcpListener,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
) -> Result<LocalProxyHandle> {
    spawn_with_listener_and_vlan_cidrs(
        std_listener,
        dispatcher,
        resolver,
        metrics,
        empty_vlan_priority_cidrs(),
    )
}

/// Adopts an already-bound loopback-only listener sharing live Virtual LAN priority CIDRs.
pub fn spawn_with_listener_and_vlan_cidrs(
    std_listener: std::net::TcpListener,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
) -> Result<LocalProxyHandle> {
    spawn_with_listener_and_vlan_dialer(
        std_listener,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        empty_vlan_dialer_slot(),
    )
}

/// Adopts an already-bound loopback-only listener with priority CIDRs and optional TCP dialer.
pub fn spawn_with_listener_and_vlan_dialer(
    std_listener: std::net::TcpListener,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> Result<LocalProxyHandle> {
    spawn_listener_with_vlan_dialer(
        std_listener,
        false,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        vlan_dialer,
    )
}

/// Adopts a loopback or LAN-shared system proxy listener.
pub fn spawn_with_listener_and_vlan_dialer_and_lan(
    std_listener: std::net::TcpListener,
    allow_lan: bool,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> Result<LocalProxyHandle> {
    spawn_listener_with_vlan_dialer(
        std_listener,
        allow_lan,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        vlan_dialer,
    )
}

fn spawn_listener_with_vlan_dialer(
    std_listener: std::net::TcpListener,
    allow_lan: bool,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> Result<LocalProxyHandle> {
    let addr = std_listener
        .local_addr()
        .context("local proxy local_addr")?;
    if allow_lan {
        ensure!(
            addr.ip().is_unspecified(),
            "local proxy listen {addr} must be unspecified for LAN sharing"
        );
    } else {
        ensure!(
            addr.ip().is_loopback(),
            "local proxy listen {addr} must be a loopback address"
        );
    }
    std_listener
        .set_nonblocking(true)
        .context("set local proxy listener nonblocking")?;
    let listener = TcpListener::from_std(std_listener).context("adopt local proxy listener")?;
    Ok(spawn_tokio_listener(
        listener,
        addr,
        LocalProxyContext {
            dispatcher,
            resolver,
            metrics,
            vlan_cidrs,
            vlan_dialer,
        },
        allow_lan,
        None,
    ))
}

fn spawn_tokio_listener(
    listener: TcpListener,
    addr: SocketAddr,
    context: LocalProxyContext,
    allow_lan: bool,
    pinned: Option<crate::routing::PolicyTarget>,
) -> LocalProxyHandle {
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut handlers = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        break;
                    };
                    if !peer_allowed(peer.ip(), allow_lan) {
                        drop(stream);
                        continue;
                    }
                    let context = context.clone();
                    let pinned = pinned.clone();
                    handlers.spawn(async move {
                        let _ = handle_client(stream, peer, &context, pinned).await;
                    });
                }
                Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
            }
        }
        drop(listener);
        handlers.abort_all();
        while handlers.join_next().await.is_some() {}
    });
    LocalProxyHandle {
        addr,
        stop_tx,
        task,
    }
}

fn peer_allowed(ip: IpAddr, allow_lan: bool) -> bool {
    if allow_lan {
        is_lan_peer(ip)
    } else {
        ip.is_loopback()
    }
}

fn is_lan_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || cgnat
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_lan_peer(IpAddr::V4(v4));
            }
            v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
        }
    }
}

struct ActiveConnGuard<'a>(&'a Metrics);

impl<'a> ActiveConnGuard<'a> {
    fn enter(metrics: &'a Metrics) -> Self {
        metrics.connections_total.fetch_add(1, Ordering::Relaxed);
        metrics.connections_active.fetch_add(1, Ordering::Relaxed);
        Self(metrics)
    }
}

impl Drop for ActiveConnGuard<'_> {
    fn drop(&mut self) {
        self.0.connections_active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
enum RequestTarget {
    Domain(String, u16),
    Ip(IpAddr, u16),
}

impl RequestTarget {
    fn from_host_port(host: &str, port: u16) -> Self {
        let bare = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        match bare.parse::<IpAddr>() {
            Ok(ip) => Self::Ip(ip, port),
            Err(_) => Self::Domain(bare.to_owned(), port),
        }
    }

    fn port(&self) -> u16 {
        match self {
            Self::Domain(_, port) | Self::Ip(_, port) => *port,
        }
    }

    fn host_string(&self) -> String {
        match self {
            Self::Domain(domain, _) => domain.clone(),
            Self::Ip(ip, _) => ip.to_string(),
        }
    }

    fn initial_dest(&self) -> Option<IpAddr> {
        match self {
            Self::Ip(ip, _) => Some(*ip),
            Self::Domain(_, _) => None,
        }
    }

    fn initial_domain(&self) -> Option<&str> {
        match self {
            Self::Domain(domain, _) => Some(domain.as_str()),
            Self::Ip(_, _) => None,
        }
    }
}

async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    context: &LocalProxyContext,
    pinned: Option<crate::routing::PolicyTarget>,
) -> io::Result<()> {
    let active_metrics = Arc::clone(&context.metrics);
    let _active = ActiveConnGuard::enter(&active_metrics);
    let mut first = [0u8; 1];
    let n = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut first))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy handshake timed out"))??;
    if n == 0 {
        return Ok(());
    }
    if first[0] == 0x05 {
        handle_socks5(stream, peer, context, pinned.clone()).await
    } else {
        handle_http(stream, peer, context, pinned).await
    }
}

async fn handle_socks5(
    mut stream: TcpStream,
    peer: SocketAddr,
    context: &LocalProxyContext,
    pinned: Option<crate::routing::PolicyTarget>,
) -> io::Result<()> {
    let mut header = [0u8; 2];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut header))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socks5 greeting timeout"))??;
    if header[0] != 0x05 {
        return Ok(());
    }
    let mut methods = vec![0u8; usize::from(header[1])];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut methods))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socks5 methods timeout"))??;
    if !methods.contains(&0x00) {
        let _ = stream.write_all(&[0x05, 0xff]).await;
        return Ok(());
    }
    stream.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut req))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "socks5 request timeout"))??;
    if req[0] != 0x05 {
        return Ok(());
    }
    if req[1] != 0x01 {
        // Reject UDP ASSOCIATE (0x03), BIND (0x02), and any unknown command explicitly.
        let _ = stream.write_all(&socks5_reply(0x07)).await;
        return Ok(());
    }
    let Some(target) = read_socks5_target(&mut stream, req[3]).await? else {
        let _ = stream.write_all(&socks5_reply(0x08)).await;
        return Ok(());
    };
    let Some(mut upstream) = open_routed(&target, peer, "SOCKS5", context, pinned.as_ref()).await
    else {
        let _ = stream.write_all(&socks5_reply(0x02)).await;
        return Ok(());
    };
    let _ = &mut upstream;
    stream.write_all(&socks5_reply(0x00)).await?;
    relay_counted(stream, upstream, &context.metrics).await
}

async fn read_socks5_target(stream: &mut TcpStream, atyp: u8) -> io::Result<Option<RequestTarget>> {
    let target = match atyp {
        0x01 => {
            let mut buf = [0u8; 6];
            stream.read_exact(&mut buf).await?;
            let ip = IpAddr::from([buf[0], buf[1], buf[2], buf[3]]);
            let port = u16::from_be_bytes([buf[4], buf[5]]);
            RequestTarget::Ip(ip, port)
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut buf = vec![0u8; usize::from(len[0]) + 2];
            stream.read_exact(&mut buf).await?;
            let host_bytes = &buf[..usize::from(len[0])];
            let Ok(host) = std::str::from_utf8(host_bytes) else {
                return Ok(None);
            };
            let port = u16::from_be_bytes([buf[buf.len() - 2], buf[buf.len() - 1]]);
            if host.is_empty() {
                return Ok(None);
            }
            RequestTarget::from_host_port(host, port)
        }
        0x04 => {
            let mut buf = [0u8; 18];
            stream.read_exact(&mut buf).await?;
            let octets: [u8; 16] = buf[..16].try_into().expect("16 ipv6 bytes");
            let ip = IpAddr::from(octets);
            let port = u16::from_be_bytes([buf[16], buf[17]]);
            RequestTarget::Ip(ip, port)
        }
        _ => return Ok(None),
    };
    Ok(Some(target))
}

fn socks5_reply(code: u8) -> [u8; 10] {
    [0x05, code, 0x00, 0x01, 0, 0, 0, 0, 0, 0]
}

async fn handle_http(
    mut stream: TcpStream,
    peer: SocketAddr,
    context: &LocalProxyContext,
    pinned: Option<crate::routing::PolicyTarget>,
) -> io::Result<()> {
    let Some((header_bytes, leftover)) = read_http_header(&mut stream).await? else {
        return Ok(());
    };
    let Ok(header_text) = std::str::from_utf8(&header_bytes) else {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        return Ok(());
    };
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(uri), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        return Ok(());
    };
    if method.eq_ignore_ascii_case("CONNECT") {
        let Ok((host, port)) = crate::config::split_host_port(uri) else {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            return Ok(());
        };
        let target = RequestTarget::from_host_port(&host, port);
        let Some(upstream) = open_routed(&target, peer, "HTTP", context, pinned.as_ref()).await
        else {
            let _ = stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
            return Ok(());
        };
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        if !leftover.is_empty() {
            // Re-inject pipelined bytes sent immediately after CONNECT headers.
            return relay_counted_with_prefix(stream, upstream, &leftover, &context.metrics).await;
        }
        return relay_counted(stream, upstream, &context.metrics).await;
    }

    let Ok(parsed) = url::Url::parse(uri) else {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        return Ok(());
    };
    if parsed.scheme() != "http" {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        return Ok(());
    }
    let Some(host) = parsed.host_str() else {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        return Ok(());
    };
    let port = parsed.port().unwrap_or(80);
    let target = RequestTarget::from_host_port(host, port);
    let Some(mut upstream) = open_routed(&target, peer, "HTTP", context, pinned.as_ref()).await
    else {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Ok(());
    };
    let origin = rewrite_http_request(method, &parsed, version, lines);
    upstream.write_all(&origin).await?;
    context
        .metrics
        .bytes_from_lan
        .fetch_add(origin.len() as u64, Ordering::Relaxed);
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
        context
            .metrics
            .bytes_from_lan
            .fetch_add(leftover.len() as u64, Ordering::Relaxed);
    }
    upstream.flush().await?;
    relay_counted(stream, upstream, &context.metrics).await
}

fn rewrite_http_request<'a>(
    method: &str,
    url: &url::Url,
    version: &str,
    headers: impl Iterator<Item = &'a str>,
) -> Vec<u8> {
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut out = format!("{method} {path} {version}\r\n");
    for line in headers {
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("proxy-connection:") || lower.starts_with("proxy-authorization:") {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.into_bytes()
}

async fn read_http_header(stream: &mut TcpStream) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "http proxy header timeout",
            ));
        }
        let n = tokio::time::timeout(remaining, stream.read(&mut chunk))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "http proxy header timeout"))??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            let end = pos + 4;
            let leftover = buf.split_off(end);
            buf.truncate(pos + 2);
            return Ok(Some((buf, leftover)));
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "http proxy header too large",
            ));
        }
    }
}

fn ip_matches_vlan_cidrs(ip: IpAddr, cidrs: &[IpNet]) -> bool {
    let canonical = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        IpAddr::V4(_) => ip,
    };
    cidrs.iter().any(|net| net.contains(&canonical))
}

async fn dial_vlan_bypass(
    ip: IpAddr,
    port: u16,
    inbound: &str,
    metrics: &Metrics,
    vlan_dialer: &VlanDialerSlot,
) -> Option<xp_transport::Flow> {
    metrics.direct_flows.fetch_add(1, Ordering::Relaxed);
    if let Some(dialer) = vlan_dialer.load_full()
        && dialer.0.handles_ip(ip)
    {
        return match dialer.0.connect(SocketAddr::new(ip, port)).await {
            Ok(flow) => Some(flow),
            Err(err) => {
                crate::client_log::warn(format!(
                    "{inbound} vlan smoltcp dial to {ip}:{port} failed: {err}"
                ));
                None
            }
        };
    }
    match crate::dispatch::direct_connect_ip_unprotected(SocketAddr::new(ip, port)).await {
        Ok(flow) => Some(flow),
        Err(err) => {
            crate::client_log::warn(format!(
                "{inbound} vlan direct dial to {ip}:{port} failed: {err}"
            ));
            None
        }
    }
}

async fn open_routed(
    target: &RequestTarget,
    peer: SocketAddr,
    inbound: &str,
    context: &LocalProxyContext,
    pinned: Option<&crate::routing::PolicyTarget>,
) -> Option<xp_transport::Flow> {
    // Highest-priority zero-DNS bypass for literal IP targets matching mounted or
    // local-overlap-suspended Virtual LAN CIDRs. Explicitly skips `SocketProtector`.
    if pinned.is_none()
        && let RequestTarget::Ip(ip, port) = *target
    {
        let cidrs = context.vlan_cidrs.load();
        if ip_matches_vlan_cidrs(ip, &cidrs) {
            return dial_vlan_bypass(ip, port, inbound, &context.metrics, &context.vlan_dialer)
                .await;
        }
    }
    let snapshot = context.dispatcher.snapshot();
    let (decision, resolved_dest) = if let Some(pinned) = pinned {
        (snapshot.decide_pinned(pinned), None)
    } else {
        let flow = FlowContext {
            dest: target.initial_dest(),
            port: target.port(),
            domain: target.initial_domain(),
            src: Some(peer.ip()),
            src_port: Some(peer.port()),
            network: "tcp",
            inbound,
            process: None,
        };
        snapshot
            .decide_routed_async(flow, |host| {
                let resolver = Arc::clone(&context.resolver);
                let dispatcher = Arc::clone(&context.dispatcher);
                async move { resolver.resolve_ip(&host, &dispatcher).await }
            })
            .await
    };
    // In `rule` mode, if a non-`no-resolve` rule triggered controlled lazy resolution and the
    // resolved IP matches a priority Virtual LAN CIDR, override any `Proxy`/`Reject` decision and
    // dial the literal IP directly without `SocketProtector` (never calling host `lookup_host`).
    if pinned.is_none()
        && let Some(resolved_ip) = resolved_dest
    {
        let cidrs = context.vlan_cidrs.load();
        if ip_matches_vlan_cidrs(resolved_ip, &cidrs) {
            return dial_vlan_bypass(
                resolved_ip,
                target.port(),
                inbound,
                &context.metrics,
                &context.vlan_dialer,
            )
            .await;
        }
    }
    let dial_target = Target::new(target.host_string(), target.port());
    match &decision.target {
        ResolvedTarget::Reject => {
            context
                .metrics
                .rejected_flows
                .fetch_add(1, Ordering::Relaxed);
            None
        }
        ResolvedTarget::Direct => {
            context.metrics.direct_flows.fetch_add(1, Ordering::Relaxed);
            match context
                .dispatcher
                .connect_routed_flow(&snapshot, &dial_target, &decision, resolved_dest)
                .await
            {
                Ok(flow) => Some(flow),
                Err(err) => {
                    let dest = format!("{}:{}", dial_target.host, dial_target.port);
                    crate::dispatch::log_flow_failure(
                        inbound, &dest, None, &snapshot, &decision, &err,
                    );
                    None
                }
            }
        }
        _ => {
            context.metrics.proxy_flows.fetch_add(1, Ordering::Relaxed);
            // Always preserve the original hostname for proxied upstreams.
            match context
                .dispatcher
                .connect_routed_flow(&snapshot, &dial_target, &decision, None)
                .await
            {
                Ok(flow) => Some(flow),
                Err(err) => {
                    let dest = format!("{}:{}", dial_target.host, dial_target.port);
                    crate::dispatch::log_flow_failure(
                        inbound, &dest, None, &snapshot, &decision, &err,
                    );
                    None
                }
            }
        }
    }
}

async fn relay_counted(
    client: TcpStream,
    upstream: xp_transport::Flow,
    metrics: &Metrics,
) -> io::Result<()> {
    relay_counted_with_prefix(client, upstream, &[], metrics).await
}

async fn relay_counted_with_prefix(
    client: TcpStream,
    mut upstream: xp_transport::Flow,
    prefix: &[u8],
    metrics: &Metrics,
) -> io::Result<()> {
    if !prefix.is_empty() {
        upstream.write_all(prefix).await?;
        metrics
            .bytes_from_lan
            .fetch_add(prefix.len() as u64, Ordering::Relaxed);
    }
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut up_read, mut up_write) = tokio::io::split(upstream);
    let c2u = async {
        let mut buf = [0u8; COPY_BUF_BYTES];
        loop {
            let n = client_read.read(&mut buf).await?;
            if n == 0 {
                let _ = up_write.shutdown().await;
                break;
            }
            up_write.write_all(&buf[..n]).await?;
            metrics
                .bytes_from_lan
                .fetch_add(n as u64, Ordering::Relaxed);
        }
        io::Result::Ok(())
    };
    let u2c = async {
        let mut buf = [0u8; COPY_BUF_BYTES];
        loop {
            let n = up_read.read(&mut buf).await?;
            if n == 0 {
                let _ = client_write.shutdown().await;
                break;
            }
            client_write.write_all(&buf[..n]).await?;
            metrics.bytes_to_lan.fetch_add(n as u64, Ordering::Relaxed);
            metrics
                .bytes_from_flow
                .fetch_add(n as u64, Ordering::Relaxed);
        }
        io::Result::Ok(())
    };
    tokio::try_join!(c2u, u2c).map(|((), ())| ())
}

#[cfg(test)]
#[path = "local_proxy_tests.rs"]
mod tests;
