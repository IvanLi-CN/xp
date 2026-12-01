//! SS2022 listener data path: credentials, TCP relay, UDP association table and the
//! activation self-test.
//!
//! One [`SsServer`] belongs to exactly one generation and is immutable afterwards, so a
//! credential rotation replaces the whole listener instead of hot-updating users. The
//! listener never inspects a byte before the SS2022 handshake: a random salt may begin
//! with `0x16`, `PRI ` or an HTTP method byte, so any byte peek would route SS sessions
//! into the TLS, h2 or fallback paths.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket, lookup_host},
    sync::{Notify, mpsc},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use xp_proxy_core::{
    GenerationManager, MembershipRef, UserSnapshot,
    ss2022::{
        ClientConfig, METHOD_2022_BLAKE3_AES_128_GCM, PSK_LEN, ReplayCache, ServerConfig,
        ServerUser, SsAddress, UdpResponseControl, UserIndex, accept_tcp_with_index, connect_tcp,
        decode_psk_b64, decode_udp_request_with_index, encode_udp_response, random_u64,
    },
};

use crate::{
    dial,
    traffic::{TrafficContext, TrafficScope},
};

/// A complete SS2022 handshake must finish inside this window.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole activation self-test (connect, handshake, echo) must finish inside this.
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(2);
const SELF_TEST_PAYLOAD: &[u8] = b"xp-proxy ss2022 self-test";
/// One UDP datagram never exceeds the IPv4 payload maximum.
const MAX_DATAGRAM: usize = 65_535;
/// Hard bound on UDP associations per listener.
const UDP_SESSION_LIMIT: usize = 1024;
/// An association that sees no client datagram for this long is closed.
const UDP_SESSION_IDLE: Duration = Duration::from_secs(60);
/// Idle-table sweeps run at most this often; shorter idles sweep proportionally faster.
const UDP_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
const UDP_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard bound on associations that may be setting up at once per listener.
const UDP_PENDING_LIMIT: usize = 1024;
/// A pending association that never completes releases its session id after this.
const UDP_PENDING_TTL: Duration = Duration::from_secs(10);
/// Prepared associations wait for the listener's UDP task in this bounded channel.
const UDP_READY_CAPACITY: usize = 64;
/// At most one protocol-error line per listener per second.
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// Status reports one endpoint id per bind-only SS2022 listener, truncated so a
/// hostile snapshot cannot grow the response without bound.
const SELF_TEST_SKIPPED_ID_LIMIT: usize = 128;

/// The active generation's bind-only self-test skips, written by every successful
/// listener start and read by `Status`.
#[derive(Default)]
pub(crate) struct SelfTestSkips {
    endpoint_ids: Mutex<Vec<String>>,
}

impl SelfTestSkips {
    pub(crate) fn reset(&self, endpoint_ids: Vec<String>) {
        *self
            .endpoint_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = endpoint_ids;
    }

    pub(crate) fn endpoint_ids(&self) -> Vec<String> {
        self.endpoint_ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Bounded endpoint id for a listener whose activation self-test was bind-only.
pub(crate) fn self_test_skip(endpoint: &str) -> Option<String> {
    (!endpoint.is_empty()).then(|| endpoint.chars().take(SELF_TEST_SKIPPED_ID_LIMIT).collect())
}

/// A stale persisted snapshot must not stop the proxy, but it must not be swallowed.
pub(crate) fn log_persisted_snapshot_warning(manager: &GenerationManager) {
    if let Some(warning) = manager.persisted_snapshot_warning() {
        eprintln!("xp-proxy: {warning}");
    }
}

/// Test-only, one-shot switch that fails the next activation self-test after its real
/// loopback roundtrip. It only exists in test builds and is consumed by the first
/// self-test result produced after the test sets it, so the generation rollback path can
/// be exercised through the real activation entry point.
#[cfg(test)]
pub(crate) static FORCE_SELF_TEST_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test-only knob that delays resolving a domain UDP target, so a regression test can
/// prove association setup never blocks the listener's accept loop. Zero disables it.
#[cfg(test)]
pub(crate) static DELAY_UDP_RESOLVE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// One generation's SS2022 listener credentials.
pub(crate) struct SsServer {
    endpoint_id: String,
    cfg: ServerConfig,
    index: UserIndex,
    user_psks: HashMap<String, [u8; PSK_LEN]>,
    /// Shared across generations of the same bind so the 60 s replay window holds.
    replay: Arc<ReplayCache>,
    last_error: Mutex<Option<Instant>>,
}

impl SsServer {
    /// Builds the fail-closed credential set of one SS2022 listener.
    ///
    /// Only users that are members of `endpoint_id` *and* carry a user PSK are
    /// authorized. A malformed entry is skipped with a log line; snapshot validation
    /// rejects those snapshots before they reach this point.
    pub(crate) fn build(
        endpoint_id: &str,
        method: &str,
        server_psk_b64: &str,
        users: &[UserSnapshot],
        memberships: &[MembershipRef],
        replay: Arc<ReplayCache>,
    ) -> Result<Self, String> {
        if method != METHOD_2022_BLAKE3_AES_128_GCM {
            return Err(format!("unsupported SS2022 method: {method}"));
        }
        let server_psk = decode_psk_b64(server_psk_b64)?;
        // Membership order is the authorization order: the first authorized member is
        // also the activation self-test identity.
        let by_id = users
            .iter()
            .map(|user| (user.user_id.as_str(), user))
            .collect::<HashMap<_, _>>();
        let mut handled = HashSet::new();
        let mut server_users = Vec::new();
        let mut user_psks = HashMap::new();
        for user_id in memberships
            .iter()
            .filter(|membership| membership.endpoint_id == endpoint_id)
            .map(|membership| membership.user_id.as_str())
        {
            if !handled.insert(user_id) {
                continue;
            }
            let Some(user) = by_id.get(user_id) else {
                eprintln!("ss2022_listener endpoint={endpoint_id} user={user_id} missing_user");
                continue;
            };
            let Some(encoded) = user.ss2022_psk_b64.as_deref() else {
                eprintln!(
                    "ss2022_listener endpoint={endpoint_id} user={} missing_user_psk",
                    user.user_id
                );
                continue;
            };
            let psk = match decode_psk_b64(encoded) {
                Ok(psk) => psk,
                Err(error) => {
                    eprintln!(
                        "ss2022_listener endpoint={endpoint_id} user={} invalid_user_psk={error}",
                        user.user_id
                    );
                    continue;
                }
            };
            user_psks.insert(user.user_id.clone(), psk);
            server_users.push(ServerUser {
                user_id: user.user_id.clone(),
                psk,
            });
        }
        let cfg = ServerConfig {
            server_psk,
            users: server_users,
        };
        let index = UserIndex::build(&cfg);
        Ok(Self {
            endpoint_id: endpoint_id.to_string(),
            cfg,
            index,
            user_psks,
            replay,
            last_error: Mutex::new(None),
        })
    }

    fn user_psk(&self, user_id: &str) -> Option<[u8; PSK_LEN]> {
        self.user_psks.get(user_id).copied()
    }

    fn first_client_config(&self) -> Option<ClientConfig> {
        self.cfg
            .users
            .first()
            .and_then(|user| self.user_psk(&user.user_id))
            .map(|user_psk| ClientConfig {
                server_psk: self.cfg.server_psk,
                user_psk,
            })
    }

    /// Throttled silent-drop log: unauthenticated probes never produce a response
    /// byte, and their line rate is decoupled from the scan rate.
    fn note_failure(&self, detail: &str) {
        let mut last = self
            .last_error
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        if last.is_some_and(|last| now.duration_since(last) < ERROR_LOG_INTERVAL) {
            return;
        }
        *last = Some(now);
        eprintln!(
            "ss2022_listener endpoint={} error={detail}",
            self.endpoint_id
        );
    }

    pub(crate) fn has_members(&self) -> bool {
        !self.cfg.users.is_empty()
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint_id
    }

    /// Activation self-test: a real loopback TCP session through this listener with the
    /// first authorized member's credentials, echoing to the activation's private sink.
    /// The bytes stay unattributed. A listener without members is bind-validated only.
    pub(crate) async fn self_test(
        &self,
        loopback: SocketAddr,
        sink: SocketAddr,
        traffic: &TrafficContext,
    ) -> Result<(), String> {
        let Some(credentials) = self.first_client_config() else {
            eprintln!(
                "ss2022_self_test endpoint={} skipped=no_members",
                self.endpoint_id
            );
            return Ok(());
        };
        self.self_test_with(loopback, sink, &credentials, traffic)
            .await
    }

    pub(crate) async fn self_test_with(
        &self,
        loopback: SocketAddr,
        sink: SocketAddr,
        credentials: &ClientConfig,
        traffic: &TrafficContext,
    ) -> Result<(), String> {
        let result = match timeout(
            SELF_TEST_TIMEOUT,
            self.run_self_test(loopback, credentials, sink, traffic),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err("self-test timed out".into()),
        };
        #[cfg(test)]
        if FORCE_SELF_TEST_FAILURE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err("self-test failure injected by test".into());
        }
        result
    }

    async fn run_self_test(
        &self,
        loopback: SocketAddr,
        credentials: &ClientConfig,
        sink_address: SocketAddr,
        traffic: &TrafficContext,
    ) -> Result<(), String> {
        let client = TcpStream::connect(loopback)
            .await
            .map_err(|error| format!("self-test connect: {error}"))?;
        let peer = client
            .local_addr()
            .map_err(|error| format!("self-test local address: {error}"))?;
        let _untracked = SelfTestPeer::new(traffic, peer);
        let mut session = connect_tcp(client, credentials, &SsAddress::Ip(sink_address))
            .await
            .map_err(|error| format!("self-test handshake: {error}"))?;
        session
            .write_all(SELF_TEST_PAYLOAD)
            .await
            .map_err(|error| format!("self-test write: {error}"))?;
        let mut echo = vec![0u8; SELF_TEST_PAYLOAD.len()];
        session
            .read_exact(&mut echo)
            .await
            .map_err(|error| format!("self-test read: {error}"))?;
        if echo != SELF_TEST_PAYLOAD {
            return Err("self-test echo mismatch".into());
        }
        Ok(())
    }
}

/// One echo sink per activation: the self-test only ever connects over loopback.
pub(crate) async fn start_self_test_sink() -> Result<(SocketAddr, JoinHandle<()>), String> {
    let sink = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| format!("self-test sink bind: {error}"))?;
    let address = sink
        .local_addr()
        .map_err(|error| format!("self-test sink address: {error}"))?;
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = sink.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let (mut read, mut write) = stream.into_split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    Ok((address, task))
}

/// Removes the self-test peer from the unattributed set even when the budget expires.
struct SelfTestPeer<'a> {
    traffic: &'a TrafficContext,
    peer: SocketAddr,
}

impl<'a> SelfTestPeer<'a> {
    fn new(traffic: &'a TrafficContext, peer: SocketAddr) -> Self {
        traffic.begin_self_test(peer);
        Self { traffic, peer }
    }
}

impl Drop for SelfTestPeer<'_> {
    fn drop(&mut self) {
        self.traffic.end_self_test(self.peer);
    }
}

/// Serves one SS2022 listener until `stop` fires; the TCP and UDP sockets live exactly
/// as long as this future, so a stopped generation releases both ports.
pub(crate) async fn serve(
    tcp: TcpListener,
    udp: UdpSocket,
    server: Arc<SsServer>,
    traffic: Arc<TrafficContext>,
    stop: Arc<Notify>,
    manager: GenerationManager,
) {
    // The UDP path runs in its own task: association setup must never delay accepts.
    let udp_task = tokio::spawn(serve_udp(udp, server.clone(), traffic.clone()));
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            accepted = tcp.accept() => match accepted {
                Ok((stream, _)) => {
                    // A drained or stopped generation answers no new handshake; the
                    // self-test runs while the generation is still Prepared/Active.
                    if matches!(
                        manager.state().0,
                        xp_proxy_core::control::GenerationState::Draining
                            | xp_proxy_core::control::GenerationState::Stopped
                    ) {
                        drop(stream);
                        continue;
                    }
                    let server = server.clone();
                    let traffic = traffic.clone();
                    tokio::spawn(serve_tcp(stream, server, traffic));
                }
                Err(error) => server.note_failure(&format!("accept: {error}")),
            },
        }
    }
    // Aborting releases the UDP socket and every association this generation owned.
    udp_task.abort();
    let _ = udp_task.await;
}

/// The dedicated UDP loop. Decoding stays here; association setup is spawned, and its
/// result arrives through a bounded channel so only a fully prepared association is
/// inserted into the table.
async fn serve_udp(udp: UdpSocket, server: Arc<SsServer>, traffic: Arc<TrafficContext>) {
    let udp = Arc::new(udp);
    let mut relay = UdpRelay::new(UDP_SESSION_IDLE);
    let (ready, mut associations) = mpsc::channel::<AssociationOutcome>(UDP_READY_CAPACITY);
    // Readers report their session id when they exit so its association is released.
    let (exits, mut exited) = mpsc::unbounded_channel::<u64>();
    let mut setups = JoinSet::new();
    let mut buffer = vec![0u8; MAX_DATAGRAM];
    loop {
        while setups.try_join_next().is_some() {}
        tokio::select! {
            received = udp.recv_from(&mut buffer) => match received {
                Ok((length, peer)) => {
                    if let Some(setup) = relay
                        .handle_datagram(&server, &traffic, &mut buffer[..length], peer)
                        .await
                    {
                        setups.spawn(prepare_association(setup, server.clone(), ready.clone()));
                    }
                }
                Err(error) => server.note_failure(&format!("udp receive: {error}")),
            },
            prepared = associations.recv() => match prepared {
                Some(outcome) => relay.accept_outcome(outcome, &server, &udp, &exits),
                // Only reached when this task's own sender is gone.
                None => return,
            },
            exit = exited.recv() => {
                if let Some(client_session_id) = exit {
                    relay.remove_session(client_session_id);
                }
            }
        }
    }
}

async fn serve_tcp(stream: TcpStream, server: Arc<SsServer>, traffic: Arc<TrafficContext>) {
    let peer = stream.peer_addr().ok();
    let _ = stream.set_nodelay(true);
    let session = match timeout(
        HANDSHAKE_TIMEOUT,
        accept_tcp_with_index(stream, &server.cfg, &server.index, &server.replay),
    )
    .await
    {
        Ok(Ok(session)) => session,
        Ok(Err(error)) => {
            // A decoder error is indistinguishable from a probe: no response bytes, one
            // throttled line.
            server.note_failure(&error.to_string());
            return;
        }
        Err(_) => {
            server.note_failure("handshake timed out");
            return;
        }
    };
    let Some(scope) = traffic.for_ss2022(session.user_id(), &server.endpoint_id, peer) else {
        server.note_failure("ss2022 membership denied");
        return;
    };
    let outbound = match connect_target(session.target()).await {
        Ok(outbound) => outbound,
        Err(error) => {
            server.note_failure(&format!("dial: {error}"));
            return;
        }
    };
    if let Err(error) = crate::relay_duplex(session, outbound, scope).await {
        server.note_failure(&format!("relay: {error:#}"));
    }
}

async fn connect_target(target: &SsAddress) -> std::io::Result<TcpStream> {
    match target {
        SsAddress::Ip(address) => TcpStream::connect(address).await,
        SsAddress::Domain(host, port) => dial::connect_authority(&format!("{host}:{port}")).await,
    }
}

/// Points a self-test at a listener-local address: the unspecified wildcard is never a
/// connectable destination.
pub(crate) fn loopback_address(local: SocketAddr) -> SocketAddr {
    let ip = match local.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(ip) => IpAddr::V4(ip),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(ip) => IpAddr::V6(ip),
    };
    SocketAddr::new(ip, local.port())
}

/// One client-to-target UDP association.
struct UdpSession {
    target: SsAddress,
    user_id: String,
    client: SocketAddr,
    upstream: Arc<UdpSocket>,
    reader: JoinHandle<()>,
    last_active: Instant,
}

/// Bounded UDP association table for one listener.
///
/// Every association owns one connected upstream socket and one reader task that turns
/// target replies into SS2022 datagrams. Both are torn down with the association, so a
/// stopped generation leaves no socket or task behind.
pub(crate) struct UdpRelay {
    idle: Duration,
    sessions: HashMap<u64, UdpSession>,
    /// Associations whose resolve/bind/connect is running in a spawned task.
    pending: HashMap<u64, Instant>,
    last_sweep: Instant,
}

impl UdpRelay {
    pub(crate) fn new(idle: Duration) -> Self {
        Self {
            idle,
            sessions: HashMap::new(),
            pending: HashMap::new(),
            last_sweep: Instant::now(),
        }
    }

    pub(crate) fn sweep(&mut self) {
        let now = Instant::now();
        let interval = UDP_SWEEP_INTERVAL.min(self.idle);
        if now.duration_since(self.last_sweep) < interval {
            return;
        }
        self.last_sweep = now;
        let expired = self
            .sessions
            .iter()
            .filter(|(_, session)| now.duration_since(session.last_active) >= self.idle)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in expired {
            self.remove_session(id);
        }
        let stale = self
            .pending
            .iter()
            .filter(|(_, started)| now.duration_since(**started) >= UDP_PENDING_TTL)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in stale {
            self.pending.remove(&id);
        }
    }

    pub(crate) async fn handle_datagram(
        &mut self,
        server: &Arc<SsServer>,
        traffic: &TrafficContext,
        datagram: &mut [u8],
        peer: SocketAddr,
    ) -> Option<AssociationSetup> {
        self.sweep();
        let request = match decode_udp_request_with_index(
            &server.cfg,
            &server.index,
            &server.replay,
            datagram,
        ) {
            Ok(request) => request,
            Err(error) => {
                server.note_failure(&error.to_string());
                return None;
            }
        };
        let client_session_id = request.client_session_id;
        let user_psk = server.user_psk(&request.user_id)?;
        let scope = traffic.for_ss2022(&request.user_id, &server.endpoint_id, Some(peer))?;
        let stale = self
            .sessions
            .get(&client_session_id)
            .is_some_and(|session| {
                session.target != request.target
                    || session.user_id != request.user_id
                    || session.client != peer
            });
        if stale {
            self.remove_session(client_session_id);
        }
        if let Some(session) = self.sessions.get_mut(&client_session_id) {
            session.last_active = Instant::now();
            let upstream = session.upstream.clone();
            match upstream.send(&request.payload).await {
                Ok(sent) if sent == request.payload.len() => scope.add_uplink(sent as u64),
                Ok(_) => {}
                Err(error) => server.note_failure(&format!("udp send: {error}")),
            }
            return None;
        }
        // A new association must not run DNS or connect on this loop. UDP is lossy, so
        // datagrams that arrive while its setup is pending are dropped.
        if self.pending.contains_key(&client_session_id) {
            return None;
        }
        if !self.start_pending(client_session_id) {
            return None;
        }
        Some(AssociationSetup {
            client_session_id,
            target: request.target,
            client: peer,
            user_id: request.user_id,
            user_psk,
            scope,
            payload: request.payload,
        })
    }

    /// Claims one pending slot. At the hard bound the datagram is dropped: evicting a
    /// live entry would let its later outcome insert behind a newer association.
    fn start_pending(&mut self, id: u64) -> bool {
        if self.pending.len() >= UDP_PENDING_LIMIT {
            return false;
        }
        self.pending.insert(id, Instant::now());
        true
    }

    /// Inserts one fully prepared association. This is the only place a session enters
    /// the table, so readers never observe a half-built association.
    pub(crate) fn accept_outcome(
        &mut self,
        outcome: AssociationOutcome,
        server: &Arc<SsServer>,
        listener: &Arc<UdpSocket>,
        exits: &mpsc::UnboundedSender<u64>,
    ) {
        let prepared = match outcome {
            AssociationOutcome::Ready(prepared) => prepared,
            AssociationOutcome::Failed { client_session_id } => {
                self.pending.remove(&client_session_id);
                return;
            }
        };
        // Only an outcome that still owns its pending slot may become a session; a
        // late result for a dropped or swept entry is discarded entirely.
        if self.pending.remove(&prepared.client_session_id).is_none() {
            return;
        }
        self.remove_session(prepared.client_session_id);
        self.evict_oldest_session();
        let server_session_id = match random_u64() {
            Ok(server_session_id) => server_session_id,
            Err(error) => {
                server.note_failure(&format!("udp session identity: {error}"));
                return;
            }
        };
        let reader = spawn_reader(ReaderRequest {
            upstream: prepared.upstream.clone(),
            listener: listener.clone(),
            server: server.clone(),
            target: prepared.target.clone(),
            client: prepared.client,
            client_session_id: prepared.client_session_id,
            server_session_id,
            user_psk: prepared.user_psk,
            scope: prepared.scope.clone(),
            exits: exits.clone(),
        });
        self.sessions.insert(
            prepared.client_session_id,
            UdpSession {
                target: prepared.target,
                user_id: prepared.user_id,
                client: prepared.client,
                upstream: prepared.upstream,
                reader,
                last_active: Instant::now(),
            },
        );
    }

    fn evict_oldest_session(&mut self) {
        if self.sessions.len() >= UDP_SESSION_LIMIT
            && let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, session)| session.last_active)
                .map(|(id, _)| *id)
        {
            self.remove_session(oldest);
        }
    }

    fn remove_session(&mut self, id: u64) {
        if let Some(session) = self.sessions.remove(&id) {
            session.reader.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn session_count(&self) -> usize {
        self.sessions.len()
    }

    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

impl Drop for UdpRelay {
    fn drop(&mut self) {
        for session in self.sessions.values() {
            session.reader.abort();
        }
    }
}

/// One association whose resolve/bind/connect runs in a spawned task. The triggering
/// datagram travels with it so the first packet is not lost; later datagrams for the
/// same session are dropped while it is pending.
pub(crate) struct AssociationSetup {
    client_session_id: u64,
    target: SsAddress,
    client: SocketAddr,
    user_id: String,
    user_psk: [u8; PSK_LEN],
    scope: TrafficScope,
    payload: Vec<u8>,
}

#[cfg(test)]
impl AssociationSetup {
    pub(crate) fn client_session_id(&self) -> u64 {
        self.client_session_id
    }
}

/// A fully prepared association handed back to the listener's UDP task.
pub(crate) struct ReadyAssociation {
    client_session_id: u64,
    upstream: Arc<UdpSocket>,
    target: SsAddress,
    client: SocketAddr,
    user_id: String,
    user_psk: [u8; PSK_LEN],
    scope: TrafficScope,
}

pub(crate) enum AssociationOutcome {
    Ready(ReadyAssociation),
    Failed { client_session_id: u64 },
}

async fn prepare_association(
    setup: AssociationSetup,
    server: Arc<SsServer>,
    ready: mpsc::Sender<AssociationOutcome>,
) {
    let client_session_id = setup.client_session_id;
    let outcome = match build_association(setup, &server).await {
        Some(prepared) => AssociationOutcome::Ready(prepared),
        None => AssociationOutcome::Failed { client_session_id },
    };
    // A bounded channel is the only queue here; a closed receiver means the listener
    // stopped and the prepared socket is simply dropped.
    let _ = ready.send(outcome).await;
}

/// Resolves, binds and connects one association, then forwards its first datagram.
pub(crate) async fn build_association(
    setup: AssociationSetup,
    server: &SsServer,
) -> Option<ReadyAssociation> {
    let address = match resolve_target(&setup.target).await {
        Ok(address) => address,
        Err(error) => {
            server.note_failure(&error);
            return None;
        }
    };
    let socket = match UdpSocket::bind(upstream_bind(address)).await {
        Ok(socket) => socket,
        Err(error) => {
            server.note_failure(&format!("udp upstream bind: {error}"));
            return None;
        }
    };
    if let Err(error) = socket.connect(address).await {
        server.note_failure(&format!("udp upstream connect: {error}"));
        return None;
    }
    match socket.send(&setup.payload).await {
        Ok(sent) if sent == setup.payload.len() => setup.scope.add_uplink(sent as u64),
        Ok(_) => {}
        Err(error) => {
            server.note_failure(&format!("udp send: {error}"));
            return None;
        }
    }
    Some(ReadyAssociation {
        client_session_id: setup.client_session_id,
        upstream: Arc::new(socket),
        target: setup.target,
        client: setup.client,
        user_id: setup.user_id,
        user_psk: setup.user_psk,
        scope: setup.scope,
    })
}

struct ReaderRequest {
    upstream: Arc<UdpSocket>,
    listener: Arc<UdpSocket>,
    server: Arc<SsServer>,
    target: SsAddress,
    client: SocketAddr,
    client_session_id: u64,
    server_session_id: u64,
    user_psk: [u8; PSK_LEN],
    scope: TrafficScope,
    /// Reports this session when the reader exits, so its association is released.
    exits: mpsc::UnboundedSender<u64>,
}

fn spawn_reader(request: ReaderRequest) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = vec![0u8; MAX_DATAGRAM];
        let mut output = Vec::with_capacity(MAX_DATAGRAM + 256);
        let mut packet_id = 0u64;
        loop {
            let length = match request.upstream.recv(&mut buffer).await {
                // A zero-length datagram is a valid reply and is answered as such.
                Ok(length) => length,
                Err(_) => break,
            };
            packet_id = packet_id.wrapping_add(1);
            output.clear();
            let control = UdpResponseControl {
                server_session_id: request.server_session_id,
                packet_id,
                client_session_id: request.client_session_id,
            };
            if encode_udp_response(
                &request.user_psk,
                &request.target,
                &control,
                &buffer[..length],
                &mut output,
            )
            .is_err()
            {
                request.server.note_failure("udp response encode failed");
                continue;
            }
            if request
                .listener
                .send_to(&output, request.client)
                .await
                .is_err()
            {
                break;
            }
            request.scope.add_downlink(length as u64);
        }
        let _ = request.exits.send(request.client_session_id);
    })
}

async fn resolve_target(target: &SsAddress) -> Result<SocketAddr, String> {
    if let SsAddress::Ip(address) = target {
        return Ok(*address);
    }
    #[cfg(test)]
    {
        let delay = DELAY_UDP_RESOLVE_MS.load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }
    let SsAddress::Domain(host, port) = target else {
        return Err("unsupported UDP target".into());
    };
    match timeout(UDP_RESOLVE_TIMEOUT, lookup_host((host.as_str(), *port))).await {
        Ok(Ok(mut addresses)) => addresses
            .next()
            .ok_or_else(|| "udp target resolved to no address".to_string()),
        Ok(Err(error)) => Err(format!("udp target resolve: {error}")),
        Err(_) => Err("udp target resolve timed out".into()),
    }
}

fn upstream_bind(address: SocketAddr) -> SocketAddr {
    if address.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    }
}
