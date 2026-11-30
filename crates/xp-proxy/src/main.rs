use anyhow::{Context, Result};
use clap::Parser;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(test)]
use tokio::net::TcpListener;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixListener, UnixStream},
    sync::Notify,
    time::{Duration, timeout},
};
use xp_proxy_core::{
    CONTROL_PROTOCOL_VERSION, GenerationManager, ProxySnapshot,
    control::{
        ControlOperation, ControlRequest, ControlResponse, FallbackSnapshot, ListenerSnapshot,
        RealitySnapshot, XmuxSnapshot, decode_frame, encode_frame,
    },
    fallback::FallbackTarget,
    reality::authenticate_client_hello_with_policy,
    tls_hello::parse_client_hello,
    vless::decode_request,
};

mod dial;
#[cfg(test)]
mod ipv6_tests;
mod listen;
mod outbound;
#[cfg(test)]
mod outbound_tests;
mod reality_stream;
mod reality_tls;
mod ss2022_listener;
#[cfg(test)]
mod ss2022_tests;
mod traffic;
mod xhttp_h2;

#[derive(Debug, Parser)]
#[command(name = "xp-proxy")]
struct Args {
    #[arg(long)]
    validate_snapshot: Option<std::path::PathBuf>,
    #[arg(long)]
    control_socket: Option<std::path::PathBuf>,
    #[arg(
        long,
        default_value = "/var/lib/xp-proxy/last-successful-snapshot.json"
    )]
    state_file: std::path::PathBuf,
    #[arg(long)]
    snapshot: Option<std::path::PathBuf>,
    /// Runs the explicit Rust outbound client instead of the control-plane listener.
    #[arg(long)]
    outbound_config: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
struct OutboundConfig {
    listen: std::net::SocketAddr,
    remote: std::net::SocketAddr,
    server_name: String,
    server_public_key: String,
    short_id: String,
    private_key: String,
    path: String,
    uuid: uuid::Uuid,
    destination_host: String,
    destination_port: u16,
    #[serde(default)]
    xmux: xp_proxy_core::XmuxSettings,
}

#[derive(Default)]
struct ListenerRuntime {
    bound: Mutex<HashMap<std::net::SocketAddr, Arc<Notify>>>,
    transition: tokio::sync::Mutex<()>,
    self_test_skipped: ss2022_listener::SelfTestSkips,
}

impl ListenerRuntime {
    fn register(&self, bind: std::net::SocketAddr) -> bool {
        let mut bound = self.bound.lock().expect("listener runtime lock poisoned");
        if bound.contains_key(&bind) {
            return false;
        }
        bound.insert(bind, Arc::new(Notify::new()));
        true
    }

    fn stop_token(&self, bind: std::net::SocketAddr) -> Option<Arc<Notify>> {
        self.bound
            .lock()
            .expect("listener runtime lock poisoned")
            .remove(&bind)
    }

    async fn stop_all(&self) -> bool {
        let tokens = self
            .bound
            .lock()
            .expect("listener runtime lock poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for token in tokens {
            // Retain a permit if a newly spawned accept task has not polled yet.
            token.notify_one();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self
                .bound
                .lock()
                .expect("listener runtime lock poisoned")
                .is_empty()
            {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(path) = args.outbound_config {
        let config: OutboundConfig = serde_json::from_slice(&std::fs::read(path)?)?;
        return run_outbound(config).await;
    }
    if let Some(path) = args.validate_snapshot {
        let bytes = std::fs::read(path)?;
        let snapshot: ProxySnapshot = serde_json::from_slice(&bytes)?;
        snapshot.validate().map_err(anyhow::Error::msg)?;
        println!("snapshot_valid generation={}", snapshot.generation);
        return Ok(());
    }
    let socket = args
        .control_socket
        .ok_or_else(|| anyhow::anyhow!("--control-socket is required"))?;
    if socket.exists() {
        std::fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o660))?;
    let manager =
        GenerationManager::new_with_persistence(&args.state_file).map_err(anyhow::Error::msg)?;
    ss2022_listener::log_persisted_snapshot_warning(&manager);
    let traffic = Arc::new(traffic::TrafficContext::fresh());
    let listener_runtime = Arc::new(ListenerRuntime::default());
    if let Some(path) = args.snapshot {
        let snapshot: ProxySnapshot = serde_json::from_slice(&std::fs::read(path)?)?;
        manager.prepare(snapshot).map_err(anyhow::Error::msg)?;
        // Bind, self-test and only then commit: a failed candidate must never become
        // the active generation.
        activate_prepared(&manager, &listener_runtime, &traffic).await?;
    }
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let manager = manager.clone();
                let listener_runtime = listener_runtime.clone();
                let traffic = traffic.clone();
                tokio::spawn(async move {
                    if let Err(error) =
                        handle_control(stream, manager, listener_runtime, traffic).await
                    {
                        eprintln!("xp-proxy control request failed: {error}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let _ = std::fs::remove_file(socket);
    Ok(())
}

async fn run_outbound(config: OutboundConfig) -> Result<()> {
    let listener = listen::bind(config.listen)?;
    let pool = Arc::new(outbound::Pool::new(config)?);
    loop {
        let (local, _) = listener.accept().await?;
        local.set_nodelay(true)?;
        let pool = pool.clone();
        tokio::spawn(async move {
            if let Err(error) = pool.relay(local).await {
                eprintln!("native outbound connection failed: {error}");
            }
        });
    }
}

async fn handle_connection(
    stream: TcpStream,
    users: Vec<xp_proxy_core::control::UserSnapshot>,
    listener: ListenerSnapshot,
    traffic: Arc<traffic::TrafficContext>,
) -> Result<()> {
    let Some(listener) = VlessListener::from_snapshot(listener) else {
        // An SS2022 listener owns its accept task and never peeks at the first byte.
        anyhow::bail!("SS2022 listener cannot use the VLESS dispatch path");
    };
    stream.set_nodelay(true)?;
    let (size, probe) = peek_probe(&stream).await?;
    if size == 4 && &probe == b"PRI " {
        return xhttp_h2::serve(
            stream,
            users,
            listener.endpoint_id,
            listener.path,
            listener.xmux.into(),
            traffic,
        )
        .await;
    }
    if size >= 1 && probe[0] == 0x16 {
        return handle_tls_or_fallback(stream, users, listener, traffic).await;
    }
    if size >= 1 && is_http_request_byte(probe[0]) {
        return handle_raw_fallback(stream, &listener, &traffic).await;
    }
    handle_vless(stream, users, listener.endpoint_id, traffic).await
}

/// VLESS listener fields after the protocol tag has been resolved.
struct VlessListener {
    endpoint_id: String,
    path: String,
    xmux: XmuxSnapshot,
    reality: RealitySnapshot,
    reality_tls_target: Option<std::net::SocketAddr>,
    fallbacks: Vec<FallbackSnapshot>,
}

impl VlessListener {
    fn from_snapshot(snapshot: ListenerSnapshot) -> Option<Self> {
        let ListenerSnapshot::VlessXhttp {
            endpoint_id,
            path,
            xmux,
            reality,
            reality_tls_target,
            fallbacks,
            ..
        } = snapshot
        else {
            return None;
        };
        Some(Self {
            endpoint_id,
            path,
            xmux,
            reality,
            reality_tls_target,
            fallbacks,
        })
    }
}

async fn peek_probe(stream: &TcpStream) -> Result<(usize, [u8; 4])> {
    let mut probe = [0u8; 4];
    let first = stream.peek(&mut probe).await?;
    if first == 0 || first >= 4 || probe[0] != b'P' {
        return Ok((first, probe));
    }
    let result = timeout(Duration::from_millis(100), async {
        loop {
            let size = stream.peek(&mut probe).await?;
            if size >= 4 || size == 0 {
                return Ok::<usize, std::io::Error>(size);
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    Ok((result.unwrap_or(Ok(first))?, probe))
}

fn is_http_request_byte(byte: u8) -> bool {
    matches!(byte, b'G' | b'P' | b'H' | b'D' | b'C' | b'O')
}

async fn handle_raw_fallback(
    inbound: TcpStream,
    listener: &VlessListener,
    traffic: &traffic::TrafficContext,
) -> Result<()> {
    let fallback = listener
        .fallbacks
        .first()
        .ok_or_else(|| anyhow::anyhow!("HTTP request has no fallback"))?;
    let target = FallbackTarget::parse(&fallback.target).map_err(anyhow::Error::msg)?;
    if !fallback.authorities.is_empty()
        && !fallback
            .authorities
            .iter()
            .any(|authority| authority == &target.authority)
    {
        anyhow::bail!("fallback authority is not allowlisted");
    }
    let outbound = dial::connect_authority(&target.authority).await?;
    relay_tcp(inbound, outbound, traffic.unattributed()).await
}

async fn relay_tcp(
    inbound: TcpStream,
    outbound: TcpStream,
    traffic: traffic::TrafficScope,
) -> Result<()> {
    relay_duplex(inbound, outbound, traffic).await
}

/// Relays bytes both ways between any two duplex streams.
///
/// The generic form exists so an authenticated `TcpServerSession<TcpStream>` and a plain
/// target stream share exactly one accounting path with the VLESS relay.
pub(crate) async fn relay_duplex<I, O>(
    inbound: I,
    outbound: O,
    traffic: traffic::TrafficScope,
) -> Result<()>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    O: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ri, mut wi) = tokio::io::split(inbound);
    let (mut ro, mut wo) = tokio::io::split(outbound);
    let uplink_counter = traffic.clone();
    let uplink = async move {
        let bytes = tokio::io::copy(&mut ri, &mut wo).await?;
        // Propagate the write-direction EOF instead of leaving the peer waiting.
        wo.shutdown().await?;
        uplink_counter.add_uplink(bytes);
        Ok::<u64, std::io::Error>(bytes)
    };
    let downlink = async move {
        let bytes = tokio::io::copy(&mut ro, &mut wi).await?;
        wi.shutdown().await?;
        traffic.add_downlink(bytes);
        Ok::<u64, std::io::Error>(bytes)
    };
    let _ = tokio::try_join!(uplink, downlink)?;
    Ok(())
}

async fn handle_tls_or_fallback(
    mut inbound: TcpStream,
    users: Vec<xp_proxy_core::control::UserSnapshot>,
    listener: VlessListener,
    traffic: Arc<traffic::TrafficContext>,
) -> Result<()> {
    let (hello, buffered_extra) = read_tls_client_hello(&mut inbound).await?;
    let reality = listener.reality;
    let endpoint_id = listener.endpoint_id.clone();
    let private_key = reality.private_key_bytes().map_err(anyhow::Error::msg)?;
    let short_ids = reality.short_id_bytes().map_err(anyhow::Error::msg)?;
    let parsed = parse_client_hello(&hello);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let authenticated = parsed.as_ref().ok().and_then(|hello| {
        authenticate_client_hello_with_policy(
            hello,
            private_key,
            &short_ids,
            &reality.server_names,
            Some(120),
            now,
        )
        .ok()
    });
    if let Some(authenticated) = authenticated {
        let server_name = parsed
            .as_ref()
            .ok()
            .and_then(|hello| hello.server_name.as_deref())
            .unwrap_or_else(|| {
                reality
                    .server_names
                    .first()
                    .map(String::as_str)
                    .unwrap_or("localhost")
            });
        let tls = reality_tls::accept(hello, buffered_extra, inbound, &authenticated, server_name)
            .await?;
        return xhttp_h2::serve(
            tls,
            users,
            endpoint_id,
            listener.path,
            listener.xmux.into(),
            traffic,
        )
        .await;
    }
    let mut outbound = if let Some(target) = listener.reality_tls_target {
        if parsed.is_err() {
            anyhow::bail!("invalid TLS ClientHello for managed REALITY fallback");
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            TcpStream::connect(target),
        )
        .await
        .context("managed REALITY TLS target dial timed out")?
        .context("managed REALITY TLS target dial failed")?
    } else {
        let fallback = listener
            .fallbacks
            .first()
            .ok_or_else(|| anyhow::anyhow!("unauthenticated TLS has no fallback"))?;
        let target = FallbackTarget::parse(&fallback.target).map_err(anyhow::Error::msg)?;
        if !fallback.authorities.is_empty()
            && !fallback
                .authorities
                .iter()
                .any(|authority| authority == &target.authority)
        {
            anyhow::bail!("fallback authority is not allowlisted");
        }
        dial::connect_authority(&target.authority).await?
    };
    let scope = traffic.unattributed();
    outbound.write_all(&hello).await?;
    scope.add_uplink(hello.len() as u64);
    if !buffered_extra.is_empty() {
        outbound.write_all(&buffered_extra).await?;
        scope.add_uplink(buffered_extra.len() as u64);
    }
    if listener.reality_tls_target.is_some() {
        let (uplink, downlink) = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await?;
        scope.add_uplink(uplink);
        scope.add_downlink(downlink);
        return Ok(());
    }
    let (mut ri, mut wi) = inbound.into_split();
    let (mut ro, mut wo) = outbound.into_split();
    let uplink_counter = scope.clone();
    let uplink = async move {
        let bytes = tokio::io::copy(&mut ri, &mut wo).await?;
        uplink_counter.add_uplink(bytes);
        Ok::<u64, std::io::Error>(bytes)
    };
    let downlink_counter = scope;
    let downlink = async move {
        let bytes = tokio::io::copy(&mut ro, &mut wi).await?;
        downlink_counter.add_downlink(bytes);
        Ok::<u64, std::io::Error>(bytes)
    };
    let _ = tokio::try_join!(uplink, downlink)?;
    Ok(())
}

async fn read_tls_client_hello(inbound: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>)> {
    const MAX_HELLO: usize = 64 * 1024;
    let mut bytes = Vec::with_capacity(4096);
    loop {
        if bytes.len() >= MAX_HELLO {
            anyhow::bail!("TLS ClientHello exceeds {MAX_HELLO} bytes");
        }
        let mut chunk = [0u8; 2048];
        let read = inbound.read(&mut chunk).await?;
        if read == 0 {
            anyhow::bail!("truncated TLS ClientHello");
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(split) = split_tls_client_hello(&bytes) {
            return Ok(split);
        }
    }
}

fn split_tls_client_hello(bytes: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let info = parse_client_hello(bytes).ok()?;
    let consumed = info.record.len();
    Some((bytes[..consumed].to_vec(), bytes[consumed..].to_vec()))
}

async fn handle_vless(
    mut inbound: TcpStream,
    users: Vec<xp_proxy_core::control::UserSnapshot>,
    endpoint_id: String,
    traffic: Arc<traffic::TrafficContext>,
) -> Result<()> {
    let (header, request, consumed) = read_vless_request(&mut inbound).await?;
    let credentials = traffic::parse_credentials(&users);
    let user_id = xp_proxy_core::authorized_user(&request, &credentials)
        .ok_or_else(|| anyhow::anyhow!("unauthorized VLESS user"))?;
    let scope = traffic.for_credential(user_id, &endpoint_id);
    let mut outbound =
        dial::connect_tcp(request.destination.0.as_str(), request.destination.1).await?;
    inbound.write_all(&[0, 0]).await?;
    if consumed < header.len() {
        let payload = &header[consumed..];
        outbound.write_all(payload).await?;
        scope.add_uplink(payload.len() as u64);
    }
    let (mut ri, mut wi) = inbound.into_split();
    let (mut ro, mut wo) = outbound.into_split();
    let uplink_counter = scope.clone();
    let downlink_counter = scope;
    let uplink = async move {
        let bytes = tokio::io::copy(&mut ri, &mut wo).await?;
        uplink_counter.add_uplink(bytes);
        Ok::<u64, std::io::Error>(bytes)
    };
    let downlink = async move {
        let bytes = tokio::io::copy(&mut ro, &mut wi).await?;
        downlink_counter.add_downlink(bytes);
        Ok::<u64, std::io::Error>(bytes)
    };
    let _ = tokio::try_join!(uplink, downlink)?;
    Ok(())
}

async fn read_vless_request(
    inbound: &mut TcpStream,
) -> Result<(Vec<u8>, xp_proxy_core::vless::VlessRequest, usize)> {
    const MAX_HEADER: usize = 8192;
    let mut header = Vec::with_capacity(256);
    loop {
        if header.len() == MAX_HEADER {
            anyhow::bail!("VLESS request header exceeds {MAX_HEADER} bytes");
        }
        let mut chunk = [0u8; 512];
        let read = inbound.read(&mut chunk).await?;
        if read == 0 {
            anyhow::bail!("empty or truncated VLESS request");
        }
        header.extend_from_slice(&chunk[..read]);
        match decode_request(&header) {
            Ok((request, consumed)) => return Ok((header, request, consumed)),
            Err(xp_proxy_core::vless::VlessRequestError::Truncated) => continue,
            Err(error) => return Err(anyhow::anyhow!(error)),
        }
    }
}

/// One staged bind. An SS2022 listener also owns a UDP socket and an immutable
/// per-generation credential set; a VLESS listener keeps today's byte-peek dispatch.
enum ListenerKind {
    Vless,
    Ss2022 {
        server: Arc<ss2022_listener::SsServer>,
        udp: tokio::net::UdpSocket,
    },
}

async fn start_snapshot_listeners(
    snapshot: ProxySnapshot,
    manager: GenerationManager,
    runtime: Arc<ListenerRuntime>,
    traffic: Arc<traffic::TrafficContext>,
) -> Result<()> {
    // Complete every bind before exposing any part of the new generation.
    // Membership counters follow the generation that owns the listeners.
    traffic.sync_memberships(
        &snapshot
            .memberships
            .iter()
            .map(|membership| (membership.user_id.clone(), membership.endpoint_id.clone()))
            .collect::<Vec<_>>(),
    );
    let mut staged = Vec::with_capacity(snapshot.listeners.len());
    for listener in &snapshot.listeners {
        let bind = listener.bind().parse::<std::net::SocketAddr>()?;
        let tcp = listen::bind(bind)?;
        let kind = match listener {
            ListenerSnapshot::VlessXhttp { .. } => ListenerKind::Vless,
            ListenerSnapshot::Ss2022 {
                endpoint_id,
                method,
                server_psk_b64,
                ..
            } => {
                let server = ss2022_listener::SsServer::build(
                    endpoint_id,
                    method,
                    server_psk_b64,
                    &snapshot.users,
                    &snapshot.memberships,
                )
                .map_err(anyhow::Error::msg)?;
                let udp = listen::bind_udp(bind)
                    .with_context(|| format!("SS2022 UDP bind failed: {bind}"))?;
                ListenerKind::Ss2022 {
                    server: Arc::new(server),
                    udp,
                }
            }
        };
        staged.push((bind, tcp, kind));
    }
    let mut self_tests = Vec::new();
    for (bind, tcp, kind) in staged {
        if !runtime.register(bind) {
            anyhow::bail!("listener already registered: {bind}");
        }
        let stop = runtime
            .bound
            .lock()
            .expect("listener runtime lock poisoned")
            .get(&bind)
            .cloned()
            .expect("listener token registered before bind");
        let runtime = runtime.clone();
        let traffic = traffic.clone();
        match kind {
            ListenerKind::Vless => {
                let manager = manager.clone();
                tokio::spawn(async move {
                    loop {
                        let accepted = tokio::select! {
                            _ = stop.notified() => break,
                            accepted = tcp.accept() => accepted,
                        };
                        let Ok((stream, _)) = accepted else {
                            break;
                        };
                        let Some(active) = manager.active_snapshot() else {
                            continue;
                        };
                        if matches!(
                            manager.state().0,
                            xp_proxy_core::control::GenerationState::Draining
                                | xp_proxy_core::control::GenerationState::Stopped
                        ) {
                            continue;
                        }
                        let Some(listener) = active
                            .listeners
                            .iter()
                            .find(|candidate| candidate.bind() == bind.to_string())
                            .cloned()
                        else {
                            continue;
                        };
                        let users = active.users;
                        let traffic = traffic.clone();
                        tokio::spawn(async move {
                            if let Err(error) =
                                handle_connection(stream, users, listener, traffic).await
                            {
                                eprintln!("proxy connection failed: {error:#}");
                            }
                        });
                    }
                    // Publish release only after the socket is closed, not just after
                    // the accept loop exits. Activation may immediately rebind it.
                    drop(tcp);
                    let _ = runtime.stop_token(bind);
                });
            }
            ListenerKind::Ss2022 { server, udp } => {
                let loopback = ss2022_listener::loopback_address(tcp.local_addr()?);
                self_tests.push((server.clone(), loopback));
                tokio::spawn(async move {
                    ss2022_listener::serve(tcp, udp, server, traffic, stop).await;
                    let _ = runtime.stop_token(bind);
                });
            }
        }
    }
    // Bound, listening and reachable through its own handshake before any generation
    // commits. A failure here drops every candidate socket and keeps the old one live.
    let mut runnable = Vec::new();
    let mut self_test_skipped = Vec::new();
    for (server, loopback) in self_tests {
        if server.has_members() {
            runnable.push((server, loopback));
        } else {
            let endpoint = server.endpoint();
            eprintln!("ss2022_self_test endpoint={} skipped=no_members", endpoint);
            self_test_skipped.extend(ss2022_listener::self_test_skip(endpoint));
        }
    }
    if !runnable.is_empty() {
        let (sink, sink_task) = match ss2022_listener::start_self_test_sink().await {
            Ok(sink) => sink,
            Err(error) => {
                let _ = runtime.stop_all().await;
                anyhow::bail!("SS2022 activation self-test sink failed: {error}");
            }
        };
        let mut failure = None;
        for (server, loopback) in runnable {
            if let Err(error) = server.self_test(loopback, sink, &traffic).await {
                failure = Some(error);
                break;
            }
        }
        sink_task.abort();
        if let Some(error) = failure {
            let _ = runtime.stop_all().await;
            anyhow::bail!("SS2022 activation self-test failed: {error}");
        }
    }
    runtime.self_test_skipped.reset(self_test_skipped);
    Ok(())
}

async fn activate_prepared(
    manager: &GenerationManager,
    runtime: &Arc<ListenerRuntime>,
    traffic: &Arc<traffic::TrafficContext>,
) -> Result<u64> {
    let snapshot = manager
        .prepared_snapshot()
        .ok_or_else(|| anyhow::anyhow!("no prepared generation"))?;
    let result =
        replace_listeners(snapshot, manager, runtime, traffic, || manager.activate()).await;
    if result.is_err() {
        manager.discard_failed_prepare();
    }
    result
}

async fn replace_listeners(
    snapshot: ProxySnapshot,
    manager: &GenerationManager,
    runtime: &Arc<ListenerRuntime>,
    traffic: &Arc<traffic::TrafficContext>,
    commit: impl FnOnce() -> Result<u64, String>,
) -> Result<u64> {
    let previous = manager.active_snapshot();
    if !runtime.stop_all().await {
        manager.stop();
        anyhow::bail!("active listeners did not release before activation");
    }
    let result = async {
        start_snapshot_listeners(snapshot, manager.clone(), runtime.clone(), traffic.clone())
            .await?;
        commit().map_err(anyhow::Error::msg)
    }
    .await;
    if result.is_err() {
        if !runtime.stop_all().await {
            manager.stop();
            anyhow::bail!("failed candidate listeners did not release");
        }
        if let Some(previous) = previous
            && let Err(error) = start_snapshot_listeners(
                previous,
                manager.clone(),
                runtime.clone(),
                traffic.clone(),
            )
            .await
        {
            manager.stop();
            anyhow::bail!(
                "candidate activation failed; previous listener recovery failed: {error}"
            );
        }
    }
    result
}

async fn handle_control(
    mut stream: UnixStream,
    manager: GenerationManager,
    listener_runtime: Arc<ListenerRuntime>,
    traffic: Arc<traffic::TrafficContext>,
) -> Result<()> {
    loop {
        let mut header = [0u8; 4];
        if stream.read_exact(&mut header).await.is_err() {
            return Ok(());
        }
        let size = u32::from_be_bytes(header) as usize;
        if size > 16 * 1024 * 1024 {
            anyhow::bail!("control frame too large");
        }
        let mut body = vec![0u8; size];
        stream.read_exact(&mut body).await?;
        let mut frame = header.to_vec();
        frame.extend_from_slice(&body);
        let request: ControlRequest = decode_frame(&frame).map_err(anyhow::Error::msg)?;
        if request.protocol_version != CONTROL_PROTOCOL_VERSION {
            anyhow::bail!("unsupported control protocol version");
        }
        let transition = listener_runtime.transition.lock().await;
        let (_, active) = manager.state();
        let is_status = matches!(&request.operation, ControlOperation::Status);
        let is_traffic_stats = matches!(&request.operation, ControlOperation::TrafficStats);
        let result = match request.operation {
            ControlOperation::Prepare { snapshot } => {
                let generation = snapshot.generation;
                manager
                    .prepare(snapshot)
                    .map(|_| generation)
                    .map_err(anyhow::Error::msg)
            }
            ControlOperation::Activate => {
                activate_prepared(&manager, &listener_runtime, &traffic).await
            }
            ControlOperation::Drain => Ok(manager.drain().or(active).unwrap_or(request.generation)),
            ControlOperation::Stop => {
                if !listener_runtime.stop_all().await {
                    anyhow::bail!("active listeners did not release before stop");
                }
                Ok(manager.stop().or(active).unwrap_or(request.generation))
            }
            ControlOperation::Rollback { generation } => {
                if active != Some(generation) {
                    Err(anyhow::anyhow!("rollback generation mismatch"))
                } else if let Some(snapshot) = manager.previous_snapshot() {
                    replace_listeners(snapshot, &manager, &listener_runtime, &traffic, || {
                        manager.rollback(generation)
                    })
                    .await
                } else {
                    Err(anyhow::anyhow!("no previous successful generation"))
                }
            }
            ControlOperation::Status => Ok(active.unwrap_or(request.generation)),
            ControlOperation::TrafficStats => Ok(active.unwrap_or(request.generation)),
        };
        let error = result.as_ref().err().map(ToString::to_string);
        let (state, generation) = manager.state();
        // Capability is a property of the active generation, not of this build: a
        // snapshot written by an older XP cannot attribute traffic per membership.
        let membership_identity_ready = manager
            .active_snapshot()
            .is_some_and(|snapshot| snapshot.has_membership_identity());
        // Read under the transition lock so both fields describe one generation.
        let managed_tls_fallback = is_status
            .then(|| manager.active_managed_tls_fallback())
            .flatten();
        let response = ControlResponse {
            protocol_version: request.protocol_version,
            request_id: request.request_id,
            generation: generation.or(result.ok()).unwrap_or(request.generation),
            state,
            error,
            metrics: Some(traffic.global().snapshot()),
            reality_tls_fallback_v1: is_status,
            traffic_stats_v1: is_status && membership_identity_ready,
            membership_stats: if is_traffic_stats && membership_identity_ready {
                traffic.membership_stats()
            } else {
                Vec::new()
            },
            managed_tls_fallback_ready: managed_tls_fallback.as_ref().map(|(ready, _)| *ready),
            managed_tls_fallback_reason: managed_tls_fallback.and_then(|(_, reason)| reason),
            self_test_skipped: if is_status {
                listener_runtime.self_test_skipped.endpoint_ids()
            } else {
                Vec::new()
            },
        };
        // The response snapshot is serialized with the operation, but a slow
        // reader must not hold the shared state-transition lock during I/O.
        drop(transition);
        stream.write_all(&encode_frame(&response)?).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x25519_dalek::{PublicKey, StaticSecret};
    use xp_proxy_core::reality::{RealityClientHelloConfig, build_client_hello};

    #[tokio::test]
    async fn outbound_returns_receive_window_for_repeated_and_large_responses() {
        use base64::Engine;
        use xp_proxy_core::control::{
            ListenerSnapshot, RealitySnapshot, UserSnapshot, XmuxSnapshot,
        };
        timeout(Duration::from_secs(5), async {
            let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = echo.local_addr().unwrap();
            let echo_task = tokio::spawn(async move {
                let (mut tcp, _) = echo.accept().await.unwrap();
                tcp.set_nodelay(true).unwrap();
                for _ in 0..80 {
                    let mut data = [0; 1024];
                    tcp.read_exact(&mut data).await.unwrap();
                    tcp.write_all(&data).await.unwrap();
                }
                tcp.write_all(&vec![77; 128 * 1024]).await.unwrap();
            });
            let remote = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = remote.local_addr().unwrap();
            let private = [9; 32];
            let public = PublicKey::from(&StaticSecret::from(private));
            let encode =
                |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
            let user = uuid::Uuid::new_v4();
            let snapshot = ListenerSnapshot::VlessXhttp {
                bind: address.to_string(),
                endpoint_id: String::new(),
                path: "/xp-xhttp".into(),
                xmux: XmuxSnapshot::default(),
                fallbacks: vec![],
                reality_tls_target: None,
                reality: RealitySnapshot {
                    dest: "127.0.0.1:1".into(),
                    server_names: vec!["example.test".into()],
                    short_ids: vec!["aaaaaaaaaaaaaaaa".into()],
                    private_key: encode(&private),
                },
            };
            let server = tokio::spawn(async move {
                let (tcp, _) = remote.accept().await.unwrap();
                handle_connection(
                    tcp,
                    vec![UserSnapshot {
                        uuid: user.to_string(),
                        user_id: String::new(),
                        ss2022_psk_b64: None,
                    }],
                    snapshot,
                    Arc::new(traffic::TrafficContext::fresh()),
                )
                .await
                .unwrap();
            });
            let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(local.local_addr().unwrap())
                .await
                .unwrap();
            client.set_nodelay(true).unwrap();
            let (tcp, _) = local.accept().await.unwrap();
            let config = OutboundConfig {
                listen: local.local_addr().unwrap(),
                remote: address,
                server_name: "example.test".into(),
                server_public_key: encode(public.as_bytes()),
                short_id: "aaaaaaaaaaaaaaaa".into(),
                private_key: encode(&[7; 32]),
                path: "/xp-xhttp".into(),
                uuid: user,
                destination_host: origin.ip().to_string(),
                destination_port: origin.port(),
                xmux: xp_proxy_core::XmuxSettings::default(),
            };
            let pool = Arc::new(outbound::Pool::new(config).unwrap());
            let relay = tokio::spawn(async move { pool.relay(tcp).await });
            for i in 0..80 {
                let data = [i as u8; 1024];
                client.write_all(&data).await.unwrap();
                let mut received = [0; 1024];
                client.read_exact(&mut received).await.unwrap();
                assert_eq!(received, data);
            }
            let mut bulk = vec![0; 128 * 1024];
            client.read_exact(&mut bulk).await.unwrap();
            assert_eq!(bulk, vec![77; 128 * 1024]);
            client.shutdown().await.unwrap();
            relay.await.unwrap().unwrap();
            echo_task.await.unwrap();
            server.abort();
        })
        .await
        .expect("outbound must release receive window beyond 65535 bytes");
    }

    #[test]
    fn split_client_hello_preserves_buffered_tail() {
        let server_private = [9u8; 32];
        let config = RealityClientHelloConfig {
            server_name: "origin.example".into(),
            server_public_key: PublicKey::from(&StaticSecret::from(server_private)).to_bytes(),
            short_id: vec![1, 2, 3, 4, 5, 6, 7, 8],
            unix_seconds: 1_700_000_000,
            version: [1, 8, 0, 0],
            alpn: vec!["h2".into()],
        };
        let (hello, _) = build_client_hello(&config, [7u8; 32], [3u8; 32], [4u8; 16]).unwrap();
        let tail = b"buffered application bytes";
        let mut input = hello.clone();
        input.extend_from_slice(tail);
        let (parsed, buffered) = split_tls_client_hello(&input).unwrap();
        assert_eq!(parsed, hello);
        assert_eq!(buffered, tail);
    }

    #[test]
    fn recognizes_http_methods_without_treating_vless_as_fallback() {
        assert!(is_http_request_byte(b'G'));
        assert!(is_http_request_byte(b'P'));
        assert!(is_http_request_byte(b'C'));
        assert!(!is_http_request_byte(1));
        assert!(!is_http_request_byte(b'Z'));
    }
}
