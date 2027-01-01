//! Control endpoint for `--role core` (ADR 0051, ADR 0060).
//!
//! Uses bounded Unix `SCM_RIGHTS` framing (`1 MiB` cap) so `Prepare` snapshots never
//! truncate while `AttachVlanTun` delivers kernel-owned `xpvN` descriptors to the
//! unprivileged core process.

use crate::config::{ClientConfig, DnsConfig, SnifferConfig, build_routing_snapshot_with_health};
use crate::dispatch::{Dispatcher, RoutingSnapshot};
use crate::metrics::{Metrics, MetricsSnapshot};
use crate::profile::ResourceProfile;
use crate::vlan::VlanRuntimeStatus;
use crate::vlan::dial::RealHubDialer;
use crate::vlan::manager::{VlanManager, VlanManagerTiming};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use xp_proxy_core::scm_rights::{
    recv_async_json_with_optional_fd_bounded, send_async_json_with_optional_fd_bounded,
};
use xp_proxy_core::vlan_auth::decode_key_b64;

pub const PROTOCOL_VERSION: u32 = 2;
pub const MAX_FRAME: usize = 1 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

struct PendingSnapshot {
    generation: u64,
    snapshot: RoutingSnapshot,
    config: ClientConfig,
}

type NetworkConfig = (DnsConfig, BTreeMap<String, Vec<String>>, SnifferConfig);

/// Shared core state exposed to the control endpoint.
pub struct CoreState {
    pub metrics: Arc<Metrics>,
    pub generation: AtomicU64,
    pub status: Mutex<GenerationState>,
    /// Bumped for every `Prepare`, so an activation can only apply the snapshot it was
    /// handed and a newer prepare invalidates an older one.
    prepared: AtomicU64,
    pending: Mutex<Option<PendingSnapshot>>,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<crate::dns::Resolver>,
    network: Mutex<Option<NetworkConfig>>,
    pub vlan_manager: Arc<VlanManager>,
    profile: ResourceProfile,
    pub shutdown: Notify,
}

impl CoreState {
    pub fn new(
        metrics: Arc<Metrics>,
        dispatcher: Arc<Dispatcher>,
        resolver: Arc<crate::dns::Resolver>,
        profile: ResourceProfile,
    ) -> Self {
        let vlan_manager = Arc::new(VlanManager::new(
            Arc::new(RealHubDialer),
            cfg!(target_os = "linux"),
            VlanManagerTiming::default(),
        ));
        Self::with_vlan_manager(metrics, dispatcher, resolver, vlan_manager, profile)
    }

    pub fn with_vlan_manager(
        metrics: Arc<Metrics>,
        dispatcher: Arc<Dispatcher>,
        resolver: Arc<crate::dns::Resolver>,
        vlan_manager: Arc<VlanManager>,
        profile: ResourceProfile,
    ) -> Self {
        Self {
            metrics,
            generation: AtomicU64::new(1),
            status: Mutex::new(GenerationState::Active),
            // The staged counter starts one above the running generation, so the first
            // `prepare`/`activate` advances past the value a fresh core reports.
            prepared: AtomicU64::new(2),
            pending: Mutex::new(None),
            dispatcher,
            resolver,
            network: Mutex::new(None),
            vlan_manager,
            profile,
            shutdown: Notify::new(),
        }
    }

    fn state(&self) -> GenerationState {
        *self.status.lock().expect("status")
    }

    fn set_state(&self, state: GenerationState) {
        *self.status.lock().expect("status") = state;
    }
}

/// Generation lifecycle, mirroring the server's state names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationState {
    Idle,
    Prepared,
    Active,
    Draining,
    Stopped,
    Rejected,
    Failed,
}

#[derive(Debug, Deserialize)]
struct ClientRequest {
    protocol_version: u32,
    request_id: u64,
    operation: Operation,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    Status,
    Prepare {
        snapshot: Value,
    },
    Activate {
        generation: u64,
    },
    AttachVlanTun {
        vlan_id: String,
        iface_name: String,
        mtu: u16,
    },
    DetachVlanTun {
        vlan_id: String,
    },
    Drain,
    Stop,
    Rollback {
        generation: u64,
    },
}

#[derive(Debug, Serialize)]
struct ClientResponse {
    protocol_version: u32,
    version: String,
    pid: u32,
    request_id: u64,
    generation: u64,
    state: GenerationState,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<MetricsSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_lans: Option<Vec<VlanRuntimeStatus>>,
}

/// Serves the control socket until the listener fails.
pub async fn serve(path: PathBuf, state: Arc<CoreState>) -> io::Result<()> {
    // An empty parent is the current directory, and `set_permissions("")` fails with ENOENT.
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        // Only a directory this endpoint creates is narrowed: an operator-supplied parent
        // such as /tmp is shared.
        let existed = tokio::fs::try_exists(parent).await?;
        tokio::fs::create_dir_all(parent).await?;
        if !existed {
            // The socket carries root-only authority. Restricting the directory before
            // bind means the inode mode is never the only gate, not even for an instant.
            tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).await?;
        }
    }
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let _ = handle(stream, state).await;
        });
    }
}

async fn handle(stream: UnixStream, state: Arc<CoreState>) -> io::Result<()> {
    while let Some((frame, fd)) =
        recv_async_json_with_optional_fd_bounded(&stream, MAX_FRAME).await?
    {
        let response = dispatch(&frame, fd, &state).await;
        let encoded = serde_json::to_vec(&response).map_err(io::Error::other)?;
        send_async_json_with_optional_fd_bounded(&stream, &encoded, None, MAX_FRAME).await?;
        // The reply has to leave before the shutdown waiter can end the process, or the
        // caller sees EOF for a Stop that succeeded. `notify_one` also stores a permit, so a
        // Stop that wins the startup race still wakes `core::run` once it selects.
        if response.state == GenerationState::Stopped {
            state.shutdown.notify_one();
        }
    }
    Ok(())
}

async fn dispatch(frame: &[u8], attached_fd: Option<OwnedFd>, state: &CoreState) -> ClientResponse {
    let request: ClientRequest = match serde_json::from_slice(frame) {
        Ok(request) => request,
        Err(error) => {
            return ClientResponse {
                protocol_version: PROTOCOL_VERSION,
                version: crate::version().to_owned(),
                pid: std::process::id(),
                request_id: 0,
                generation: state.generation.load(Ordering::Relaxed),
                state: state.state(),
                ok: false,
                error: Some(format!("invalid request: {error}")),
                metrics: None,
                virtual_lans: None,
            };
        }
    };
    if request.protocol_version != PROTOCOL_VERSION {
        return ClientResponse {
            protocol_version: PROTOCOL_VERSION,
            version: crate::version().to_owned(),
            pid: std::process::id(),
            request_id: request.request_id,
            generation: state.generation.load(Ordering::Relaxed),
            state: state.state(),
            ok: false,
            error: Some(format!(
                "protocol_version {} unsupported",
                request.protocol_version
            )),
            metrics: None,
            virtual_lans: None,
        };
    }
    match request.operation {
        Operation::Status => ClientResponse {
            protocol_version: PROTOCOL_VERSION,
            version: crate::version().to_owned(),
            pid: std::process::id(),
            request_id: request.request_id,
            generation: state.generation.load(Ordering::Relaxed),
            state: state.state(),
            ok: true,
            error: None,
            metrics: Some(state.metrics.snapshot()),
            virtual_lans: Some(state.vlan_manager.statuses()),
        },
        Operation::Prepare { snapshot } => {
            let prepared = async {
                let config: ClientConfig = serde_json::from_value(snapshot)
                    .map_err(|error| format!("invalid snapshot: {error}"))?;
                config
                    .validate_with(state.profile)
                    .map_err(|error| format!("invalid snapshot: {error:#}"))?;
                let previous = state.dispatcher.snapshot();
                let next_fingerprints = config.endpoint_fingerprints();
                let changed: BTreeSet<String> = previous
                    .endpoint_fingerprints
                    .keys()
                    .chain(next_fingerprints.keys())
                    .filter(|id| {
                        previous.endpoint_fingerprints.get(*id) != next_fingerprints.get(*id)
                    })
                    .cloned()
                    .collect();
                let health = Arc::new(previous.rules.groups.health().filtered(&changed));
                let routing =
                    build_routing_snapshot_with_health(&config, state.profile, Some(health))
                        .await
                        .map_err(|error| format!("{error}"))?;
                Ok::<(RoutingSnapshot, ClientConfig), String>((routing, config))
            }
            .await;
            match prepared {
                Ok((snapshot, config)) => {
                    let mut pending = state.pending.lock().expect("pending");
                    let staged = state.prepared.fetch_add(1, Ordering::Relaxed);
                    *pending = Some(PendingSnapshot {
                        generation: staged,
                        snapshot,
                        config,
                    });
                    drop(pending);
                    state.set_state(GenerationState::Prepared);
                    reply_with(state, request.request_id, staged, true, None)
                }
                Err(error) => {
                    state.set_state(GenerationState::Rejected);
                    reply(state, request.request_id, false, Some(error))
                }
            }
        }
        Operation::Activate { generation } => {
            let mut pending = state.pending.lock().expect("pending");
            let Some(staged_entry) = pending.as_ref() else {
                drop(pending);
                state.set_state(GenerationState::Rejected);
                return reply(
                    state,
                    request.request_id,
                    false,
                    Some("no prepared snapshot".into()),
                );
            };
            let staged = staged_entry.generation;
            if staged != generation {
                drop(pending);
                state.set_state(GenerationState::Rejected);
                return reply(
                    state,
                    request.request_id,
                    false,
                    Some(format!(
                        "generation {generation} is stale: snapshot {staged} is pending"
                    )),
                );
            }
            let entry = pending.take().expect("generation matched");
            drop(pending);
            apply_network_config(state, &entry.config);
            if state.dispatcher.replace(entry.snapshot) {
                state.resolver.clear();
            }
            sync_core_vlan_manager(state, &entry.config);
            state.generation.store(generation, Ordering::Relaxed);
            state.set_state(GenerationState::Active);
            reply(state, request.request_id, true, None)
        }
        Operation::AttachVlanTun {
            vlan_id,
            iface_name,
            mtu,
        } => {
            let Some(fd) = attached_fd else {
                return reply(
                    state,
                    request.request_id,
                    false,
                    Some("attach_vlan_tun requires an SCM_RIGHTS fd".into()),
                );
            };
            let result = attach_vlan_fd(state, &vlan_id, fd, &iface_name, usize::from(mtu));
            match result {
                Ok(()) => reply(state, request.request_id, true, None),
                Err(error) => reply(state, request.request_id, false, Some(format!("{error:#}"))),
            }
        }
        Operation::DetachVlanTun { vlan_id } => {
            state.vlan_manager.detach_packet_io(&vlan_id);
            reply(state, request.request_id, true, None)
        }
        Operation::Drain => reply(
            state,
            request.request_id,
            false,
            Some("drain is not implemented".into()),
        ),
        Operation::Stop => {
            state.set_state(GenerationState::Stopped);
            reply(state, request.request_id, true, None)
        }
        Operation::Rollback { generation: _ } => reply(
            state,
            request.request_id,
            false,
            Some("rollback is not implemented".into()),
        ),
    }
}

fn apply_network_config(state: &CoreState, config: &ClientConfig) {
    let next = (
        config.dns.clone(),
        config.routing.geoip.clone(),
        config.sniffer.clone(),
    );
    let mut active = state.network.lock().expect("network");
    let dns_changed = active
        .as_ref()
        .is_none_or(|previous| previous.0 != next.0 || previous.1 != next.1);
    let sniffer_changed = active.as_ref().is_none_or(|previous| previous.2 != next.2);
    if dns_changed {
        state.resolver.reload(&next.0, &next.1, state.profile);
    }
    if sniffer_changed {
        state.resolver.reload_sniffer(&next.2, state.profile);
    }
    state.resolver.reload_diagnostics(&config.diagnostics);
    if dns_changed || sniffer_changed {
        *active = Some(next);
    }
}

fn sync_core_vlan_manager(state: &CoreState, config: &ClientConfig) {
    let seed = config
        .vlan_peer_private_key
        .as_deref()
        .and_then(|raw| decode_key_b64(raw).ok());
    state.vlan_manager.set_peer_seed(seed);
    let protector = config.wan_iface.as_deref().and_then(|iface| {
        xp_transport::InterfaceSocketProtector::new(iface)
            .ok()
            .map(|p| Arc::new(p) as Arc<dyn xp_transport::SocketProtector>)
    });
    state.vlan_manager.notify_network_changed(protector);
    state
        .vlan_manager
        .set_bootstrap_dns(Some(state.dispatcher.snapshot().dns_upstream), false);
    state.vlan_manager.set_proxy_dns_policy(
        config.dns.proxy_server_nameserver_policy.clone(),
        config.dns.default_nameserver.clone(),
    );
    let vlans = config
        .projection
        .as_ref()
        .and_then(|proj| proj.virtual_lans.as_deref())
        .unwrap_or(&[]);
    state.vlan_manager.update_topology(
        vlans,
        &config.endpoints,
        &config.vlan_mounts,
        config.vlan_default_enabled(),
    );
}

#[cfg(target_os = "linux")]
fn attach_vlan_fd(
    state: &CoreState,
    vlan_id: &str,
    fd: OwnedFd,
    iface_name: &str,
    mtu: usize,
) -> anyhow::Result<()> {
    let io = crate::packet_io::linux::TunDevice::from_fd(fd, iface_name, mtu)?;
    state.vlan_manager.attach_packet_io(vlan_id, io)
}

#[cfg(not(target_os = "linux"))]
fn attach_vlan_fd(
    state: &CoreState,
    vlan_id: &str,
    fd: OwnedFd,
    _iface_name: &str,
    _mtu: usize,
) -> anyhow::Result<()> {
    let io = crate::unix_packet_io::UnixFdPacketIo::new(fd)?;
    state.vlan_manager.attach_packet_io(vlan_id, io)
}

fn reply(state: &CoreState, request_id: u64, ok: bool, error: Option<String>) -> ClientResponse {
    reply_with(
        state,
        request_id,
        state.generation.load(Ordering::Relaxed),
        ok,
        error,
    )
}

fn reply_with(
    state: &CoreState,
    request_id: u64,
    generation: u64,
    ok: bool,
    error: Option<String>,
) -> ClientResponse {
    ClientResponse {
        protocol_version: PROTOCOL_VERSION,
        version: crate::version().to_owned(),
        pid: std::process::id(),
        request_id,
        generation,
        state: state.state(),
        ok,
        error,
        metrics: None,
        virtual_lans: None,
    }
}

/// Reply shape returned to daemon callers.
#[derive(Debug, Serialize, Deserialize)]
pub struct StatusReply {
    pub protocol_version: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub pid: u32,
    pub request_id: u64,
    pub generation: u64,
    pub state: GenerationState,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub metrics: Option<MetricsSnapshot>,
    #[serde(default)]
    pub virtual_lans: Option<Vec<VlanRuntimeStatus>>,
}

/// Sends one request to the core control socket without an attached descriptor.
pub async fn request(path: &std::path::Path, operation: Operation) -> io::Result<StatusReply> {
    request_with_fd(path, operation, None).await
}

/// Sends one request to the core control socket with an optional `SCM_RIGHTS` descriptor.
pub async fn request_with_fd(
    path: &std::path::Path,
    operation: Operation,
    fd: Option<RawFd>,
) -> io::Result<StatusReply> {
    let stream = UnixStream::connect(path).await?;
    let body = serde_json::to_vec(&serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": 1,
        "operation": operation,
    }))
    .map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let (frame, _reply_fd) = tokio::time::timeout(REQUEST_TIMEOUT, async {
        send_async_json_with_optional_fd_bounded(&stream, &body, fd, MAX_FRAME).await?;
        recv_async_json_with_optional_fd_bounded(&stream, MAX_FRAME).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "control reply timed out"))??
    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "control closed"))?;
    let reply: StatusReply = serde_json::from_slice(&frame).map_err(io::Error::other)?;
    if reply.protocol_version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "control replied protocol_version {} (expected {PROTOCOL_VERSION})",
                reply.protocol_version
            ),
        ));
    }
    Ok(reply)
}

/// Queries the core state.
pub async fn status(path: &std::path::Path) -> io::Result<StatusReply> {
    request(path, Operation::Status).await
}

/// Waits for a freshly started core to answer on its control socket.
pub async fn wait_ready(
    path: &std::path::Path,
    child: &mut tokio::process::Child,
) -> io::Result<StatusReply> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "control socket not ready");
    for _ in 0..50 {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(io::Error::other(format!(
                "core exited during startup ({status})"
            )));
        }
        match tokio::time::timeout(Duration::from_millis(500), status(path)).await {
            Ok(Ok(reply)) => return Ok(reply),
            Ok(Err(error)) => last = error,
            Err(_) => last = io::Error::new(io::ErrorKind::TimedOut, "status timed out"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(last)
}

/// Asks the core to exit.
pub async fn stop(path: &std::path::Path) -> io::Result<StatusReply> {
    request(path, Operation::Stop).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        ClientConfig, DnsConfig, Endpoint, LimitsConfig, ProjectedVirtualLan, ProjectionState,
        ServerConfig, TransportConfig, TunConfig,
    };
    use crate::dispatch::Dispatcher;
    use crate::dns::Resolver;
    use crate::metrics::Metrics;
    use crate::routing::{RoutingConfig, RoutingMode};
    use std::collections::BTreeMap;
    use std::os::fd::{AsRawFd, FromRawFd};
    use xp_proxy_core::vlan_auth::{encode_key_b64, generate_seed};

    async fn test_state() -> (Arc<CoreState>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "xp-client-ctrl-v2-{}-{}",
            std::process::id(),
            rand_tag()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let sock = dir.join("core.sock");
        let cfg = ClientConfig {
            schema_version: 1,
            wan_iface: None,
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 64,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                cache_max_size: 64,
                ..DnsConfig::default()
            },
            sniffer: Default::default(),
            diagnostics: Default::default(),
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            projection: None,
            reality_private_key: None,
            vlan_peer_private_key: None,
            vlan_peer_name: None,
            vlan_mounts: BTreeMap::new(),
            ingress: None,
            routing: RoutingConfig {
                mode: RoutingMode::Direct,
                ..Default::default()
            },
        };
        let snap = crate::config::build_routing_snapshot(&cfg, ResourceProfile::Soft)
            .await
            .unwrap();
        let state = Arc::new(CoreState::new(
            Arc::new(Metrics::new()),
            Arc::new(Dispatcher::new(snap)),
            Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 64)),
            ResourceProfile::Soft,
        ));
        (state, sock)
    }

    fn rand_tag() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    fn dgram_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    #[tokio::test]
    async fn control_v2_prepare_attach_vlan_fd_and_detach() {
        assert_eq!(PROTOCOL_VERSION, 2);
        let (state, sock) = test_state().await;
        let server_state = state.clone();
        let server_sock = sock.clone();
        let server = tokio::spawn(async move {
            let _ = serve(server_sock, server_state).await;
        });
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Attach without an fd must be rejected.
        let err = request(
            &sock,
            Operation::AttachVlanTun {
                vlan_id: "home".into(),
                iface_name: "xpv0".into(),
                mtu: 1380,
            },
        )
        .await
        .unwrap();
        assert!(!err.ok);

        // Prepare a snapshot containing a Virtual LAN and large comments (>128 KiB).
        let seed = generate_seed().unwrap();
        let cfg = ClientConfig {
            schema_version: 1,
            wan_iface: None,
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 64,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                cache_max_size: 64,
                ..DnsConfig::default()
            },
            sniffer: Default::default(),
            diagnostics: Default::default(),
            server: None,
            endpoints: vec![Endpoint {
                id: "ep-hy2".into(),
                name: "hy2".into(),
                node_id: Some("node-1".into()),
                node_name: None,
                region: None,
                server: ServerConfig {
                    dialer_proxy: None,
                    address: "198.51.100.1:8443".into(),
                    transport: TransportConfig::Hysteria2 {
                        server_name: "edge.example.com".into(),
                        auth: "u:p".into(),
                        cert_pin_sha256: None,
                        obfs_password: None,
                        allow_insecure: false,
                    },
                },
            }],
            selected: "ep-hy2".into(),
            subscription: None,
            projection: Some(ProjectionState {
                generation: "g1".into(),
                interval_secs: None,
                preferred_selected: String::new(),
                quota: None,
                virtual_lans: Some(vec![ProjectedVirtualLan {
                    cluster_id: "c1".into(),
                    user_id: "u1".into(),
                    vlan_id: "home".into(),
                    name: "Home".into(),
                    virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
                    virtual_ipv6_cidr: None,
                    peer_id: "p1".into(),
                    virtual_ipv4: Some("100.64.10.2".into()),
                    virtual_ipv6: None,
                    hub_node_id: "node-1".into(),
                    hub_endpoint_ids: vec!["ep-hy2".into()],
                    exported_subnets: Vec::new(),
                    remote_subnets: Vec::new(),
                    payload_mtu: 1380,
                }]),
            }),
            reality_private_key: None,
            vlan_peer_private_key: Some(encode_key_b64(&seed)),
            vlan_peer_name: Some("router".into()),
            vlan_mounts: BTreeMap::new(),
            ingress: None,
            routing: RoutingConfig {
                mode: RoutingMode::Direct,
                rules: vec![format!("# {}", "a".repeat(200_000))],
                ..Default::default()
            },
        };
        let prep = request(
            &sock,
            Operation::Prepare {
                snapshot: serde_json::to_value(&cfg).unwrap(),
            },
        )
        .await
        .unwrap();
        assert!(prep.ok, "{:?}", prep.error);
        let act = request(
            &sock,
            Operation::Activate {
                generation: prep.generation,
            },
        )
        .await
        .unwrap();
        assert!(act.ok, "{:?}", act.error);

        let (fd_a, _fd_b) = dgram_pair();
        let attach = request_with_fd(
            &sock,
            Operation::AttachVlanTun {
                vlan_id: "home".into(),
                iface_name: "xpv0".into(),
                mtu: 1380,
            },
            Some(fd_a.as_raw_fd()),
        )
        .await
        .unwrap();
        assert!(attach.ok, "{:?}", attach.error);

        let st = status(&sock).await.unwrap();
        assert_eq!(st.virtual_lans.unwrap()[0].vlan_id, "home");

        let detach = request(
            &sock,
            Operation::DetachVlanTun {
                vlan_id: "home".into(),
            },
        )
        .await
        .unwrap();
        assert!(detach.ok);

        state.vlan_manager.shutdown().await;
        server.abort();
        let _ = tokio::fs::remove_dir_all(sock.parent().unwrap()).await;
    }
}
