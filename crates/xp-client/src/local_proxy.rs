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
    ensure!(
        listen.ip().is_loopback(),
        "local proxy listen {listen} must be a loopback address"
    );
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("bind local proxy {listen}"))?;
    let addr = listener.local_addr().context("local proxy local_addr")?;
    Ok(spawn_tokio_listener(
        listener,
        addr,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        vlan_dialer,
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
    let addr = std_listener
        .local_addr()
        .context("local proxy local_addr")?;
    ensure!(
        addr.ip().is_loopback(),
        "local proxy listen {addr} must be a loopback address"
    );
    std_listener
        .set_nonblocking(true)
        .context("set local proxy listener nonblocking")?;
    let listener = TcpListener::from_std(std_listener).context("adopt local proxy listener")?;
    Ok(spawn_tokio_listener(
        listener,
        addr,
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs,
        vlan_dialer,
    ))
}

fn spawn_tokio_listener(
    listener: TcpListener,
    addr: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> LocalProxyHandle {
    dispatcher.set_resolver(Arc::clone(&resolver));
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut handlers = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        break;
                    };
                    let dispatcher = Arc::clone(&dispatcher);
                    let resolver = Arc::clone(&resolver);
                    let metrics = Arc::clone(&metrics);
                    let vlan_cidrs = Arc::clone(&vlan_cidrs);
                    let vlan_dialer = Arc::clone(&vlan_dialer);
                    handlers.spawn(async move {
                        let _ = handle_client(
                            stream, peer, dispatcher, resolver, metrics, vlan_cidrs, vlan_dialer,
                        )
                        .await;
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
}

async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
) -> io::Result<()> {
    let active_metrics = Arc::clone(&metrics);
    let _active = ActiveConnGuard::enter(&active_metrics);
    let mut first = [0u8; 1];
    let n = tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut first))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy handshake timed out"))??;
    if n == 0 {
        return Ok(());
    }
    if first[0] == 0x05 {
        handle_socks5(
            stream,
            peer,
            dispatcher,
            resolver,
            metrics,
            vlan_cidrs,
            vlan_dialer,
        )
        .await
    } else {
        handle_http(
            stream,
            peer,
            dispatcher,
            resolver,
            metrics,
            vlan_cidrs,
            vlan_dialer,
        )
        .await
    }
}

async fn handle_socks5(
    mut stream: TcpStream,
    peer: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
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
    if should_sniff_target(&resolver, peer, &target) {
        // The client waits for the SOCKS5 success reply before sending its TLS/HTTP prefix,
        // so sniffing requires acknowledging the tunnel before the final route decision.
        stream.write_all(&socks5_reply(0x00)).await?;
        let dest_ip = match &target {
            RequestTarget::Ip(ip, _) => Some(*ip),
            RequestTarget::Domain(_, _) => None,
        };
        let (prefix, sniffed) = sniff_local_prefix(
            &mut stream,
            &resolver,
            target.port(),
            dest_ip,
            None,
            Vec::new(),
        )
        .await;
        if prefix.is_empty() {
            return Ok(());
        }
        let Some(upstream) = open_routed(
            &target,
            peer,
            "SOCKS5",
            &dispatcher,
            &resolver,
            &metrics,
            &vlan_cidrs,
            &vlan_dialer,
            sniffed,
        )
        .await
        else {
            return Ok(());
        };
        return relay_counted_with_prefix(stream, upstream, &prefix, &metrics).await;
    }
    let Some(mut upstream) = open_routed(
        &target,
        peer,
        "SOCKS5",
        &dispatcher,
        &resolver,
        &metrics,
        &vlan_cidrs,
        &vlan_dialer,
        None,
    )
    .await
    else {
        let _ = stream.write_all(&socks5_reply(0x02)).await;
        return Ok(());
    };
    let _ = &mut upstream;
    stream.write_all(&socks5_reply(0x00)).await?;
    relay_counted(stream, upstream, &metrics).await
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
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    vlan_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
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
        if should_sniff_target(&resolver, peer, &target) {
            // CONNECT must complete before the client sends the prefix needed for sniffing.
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            let dest_ip = match &target {
                RequestTarget::Ip(ip, _) => Some(*ip),
                RequestTarget::Domain(_, _) => None,
            };
            let (prefix, sniffed) =
                sniff_local_prefix(&mut stream, &resolver, port, dest_ip, None, leftover).await;
            if prefix.is_empty() {
                return Ok(());
            }
            let Some(upstream) = open_routed(
                &target,
                peer,
                "HTTP",
                &dispatcher,
                &resolver,
                &metrics,
                &vlan_cidrs,
                &vlan_dialer,
                sniffed,
            )
            .await
            else {
                return Ok(());
            };
            return relay_counted_with_prefix(stream, upstream, &prefix, &metrics).await;
        }
        let Some(upstream) = open_routed(
            &target,
            peer,
            "HTTP",
            &dispatcher,
            &resolver,
            &metrics,
            &vlan_cidrs,
            &vlan_dialer,
            None,
        )
        .await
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
            return relay_counted_with_prefix(stream, upstream, &leftover, &metrics).await;
        }
        return relay_counted(stream, upstream, &metrics).await;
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
    let Some(mut upstream) = open_routed(
        &target,
        peer,
        "HTTP",
        &dispatcher,
        &resolver,
        &metrics,
        &vlan_cidrs,
        &vlan_dialer,
        None,
    )
    .await
    else {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Ok(());
    };
    let origin = rewrite_http_request(method, &parsed, version, lines);
    upstream.write_all(&origin).await?;
    metrics
        .bytes_from_lan
        .fetch_add(origin.len() as u64, Ordering::Relaxed);
    if !leftover.is_empty() {
        upstream.write_all(&leftover).await?;
        metrics
            .bytes_from_lan
            .fetch_add(leftover.len() as u64, Ordering::Relaxed);
    }
    upstream.flush().await?;
    relay_counted(stream, upstream, &metrics).await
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

fn should_sniff_target(resolver: &Resolver, peer: SocketAddr, target: &RequestTarget) -> bool {
    let RequestTarget::Ip(ip, port) = target else {
        return false;
    };
    resolver.should_sniff(Some(peer.ip()), Some(*ip), *port)
        && !resolver.sniff_failure_skipped(&ip.to_string())
}

async fn sniff_local_prefix(
    stream: &mut TcpStream,
    resolver: &Resolver,
    port: u16,
    dest_ip: Option<IpAddr>,
    domain: Option<&str>,
    mut prefix: Vec<u8>,
) -> (Vec<u8>, Option<(String, bool, Option<&'static str>)>) {
    let key = domain
        .map(str::to_owned)
        .or_else(|| dest_ip.map(|ip| ip.to_string()))
        .unwrap_or_default();
    let mut buffer = [0u8; 4096];
    loop {
        let outcome = resolver.sniff_prefix(port, &prefix);
        if let Some(host) = outcome.domain {
            if resolver.sniff_skip_domain(&host) {
                return (prefix, None);
            }
            let source = outcome.source.unwrap_or("");
            let override_dest = resolver.sniff_should_override(
                domain,
                dest_ip.is_some(),
                domain.is_some(),
                Some((host.as_str(), source)),
            );
            return (prefix, Some((host, override_dest, outcome.source)));
        }
        if outcome.need_more && prefix.len() < resolver.sniff_buffer_bytes() {
            let read = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                stream.read(&mut buffer),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
            if read == 0 {
                resolver.record_sniff_failure(&key);
                return (prefix, None);
            }
            prefix.extend_from_slice(&buffer[..read]);
            continue;
        }
        resolver.record_sniff_failure(&key);
        return (prefix, None);
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_routed(
    target: &RequestTarget,
    peer: SocketAddr,
    inbound: &str,
    dispatcher: &Arc<Dispatcher>,
    resolver: &Arc<Resolver>,
    metrics: &Metrics,
    vlan_cidrs: &VlanPriorityCidrs,
    vlan_dialer: &VlanDialerSlot,
    sniffed: Option<(String, bool, Option<&'static str>)>,
) -> Option<xp_transport::Flow> {
    // Highest-priority zero-DNS bypass for literal IP targets matching mounted or
    // local-overlap-suspended Virtual LAN CIDRs. Explicitly skips `SocketProtector`.
    if let RequestTarget::Ip(ip, port) = *target {
        let cidrs = vlan_cidrs.load();
        if ip_matches_vlan_cidrs(ip, &cidrs) {
            return dial_vlan_bypass(ip, port, inbound, metrics, vlan_dialer).await;
        }
    }
    let snapshot = dispatcher.snapshot();
    let (domain, dest) = match target {
        RequestTarget::Domain(domain, _) => (Some(domain.clone()), None),
        RequestTarget::Ip(ip, _) => {
            if resolver.is_fake_ip(*ip) {
                match resolver.fake_domain(*ip) {
                    Some(domain) => (Some(domain), None),
                    None => match sniffed.as_ref() {
                        Some((host, _, _)) => (Some(host.clone()), None),
                        None => return None,
                    },
                }
            } else {
                (resolver.domain_for(*ip), Some(*ip))
            }
        }
    };
    let (sniff_host, override_dest) = match sniffed {
        Some((host, override_dest, _source)) => (Some(host), override_dest),
        None => (None, false),
    };
    let context_dest = if override_dest { None } else { dest };
    let context = FlowContext {
        dest: context_dest,
        port: target.port(),
        domain: domain.as_deref(),
        sniff_host: sniff_host.as_deref(),
        src: Some(peer.ip()),
        src_port: Some(peer.port()),
        network: "tcp",
        inbound,
        process: None,
    };
    let (decision, resolved_dest) = snapshot
        .decide_routed_async(context, |host| {
            let resolver = Arc::clone(resolver);
            let dispatcher = Arc::clone(dispatcher);
            async move { resolver.resolve_ip(&host, &dispatcher).await }
        })
        .await;
    // In `rule` mode, if a non-`no-resolve` rule triggered controlled lazy resolution and the
    // resolved IP matches a priority Virtual LAN CIDR, override any `Proxy`/`Reject` decision and
    // dial the literal IP directly without `SocketProtector` (never calling host `lookup_host`).
    if let Some(resolved_ip) = resolved_dest {
        let cidrs = vlan_cidrs.load();
        if ip_matches_vlan_cidrs(resolved_ip, &cidrs) {
            return dial_vlan_bypass(resolved_ip, target.port(), inbound, metrics, vlan_dialer)
                .await;
        }
    }
    let final_context = FlowContext {
        dest: if override_dest {
            resolved_dest
        } else {
            resolved_dest.or(dest)
        },
        port: target.port(),
        domain: domain.as_deref(),
        sniff_host: sniff_host.as_deref(),
        src: Some(peer.ip()),
        src_port: Some(peer.port()),
        network: "tcp",
        inbound,
        process: None,
    };
    crate::dispatch::log_flow_decision(
        inbound,
        Some(peer.ip()),
        &format!("{}:{}", target.host_string(), target.port()),
        domain.as_deref(),
        sniff_host.as_deref(),
        resolved_dest,
        &snapshot,
        &decision,
        &final_context,
        resolver,
    );
    let dial_host = if override_dest {
        sniff_host
            .clone()
            .or_else(|| domain.clone())
            .unwrap_or_else(|| target.host_string())
    } else if dest.is_none() {
        domain.clone().unwrap_or_else(|| target.host_string())
    } else {
        target.host_string()
    };
    let dial_target = Target::new(dial_host, target.port());
    match &decision.target {
        ResolvedTarget::Reject => {
            metrics.rejected_flows.fetch_add(1, Ordering::Relaxed);
            None
        }
        ResolvedTarget::Direct => {
            metrics.direct_flows.fetch_add(1, Ordering::Relaxed);
            match dispatcher
                .connect_routed_flow(&snapshot, &dial_target, &decision, resolved_dest)
                .await
            {
                Ok(flow) => Some(flow),
                Err(err) => {
                    let dest = format!("{}:{}", dial_target.host, dial_target.port);
                    crate::dispatch::log_flow_failure(
                        inbound,
                        &dest,
                        domain.as_deref(),
                        &snapshot,
                        &decision,
                        &err,
                    );
                    None
                }
            }
        }
        _ => {
            metrics.proxy_flows.fetch_add(1, Ordering::Relaxed);
            // Always preserve the original hostname for proxied upstreams.
            match dispatcher
                .connect_routed_flow(&snapshot, &dial_target, &decision, None)
                .await
            {
                Ok(flow) => Some(flow),
                Err(err) => {
                    let dest = format!("{}:{}", dial_target.host, dial_target.port);
                    crate::dispatch::log_flow_failure(
                        inbound,
                        &dest,
                        domain.as_deref(),
                        &snapshot,
                        &decision,
                        &err,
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
