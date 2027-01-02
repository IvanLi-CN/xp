//! Lifecycle supervisor coordinating multiple independent Virtual LAN routers.

use crate::config::{Endpoint, ProjectedVirtualLan};
use crate::packet_io::PacketIo;
use crate::vlan::dial::{
    HandshakeContext, HandshakeError, ResolvedHubEndpoint, VlanHubDialer, perform_client_handshake,
};
use crate::vlan::router::{
    ParsedVlanPolicy, RouterConfig, SessionOutcome, SessionTiming, run_authenticated_session,
};
use crate::vlan::{UnmountReason, VlanCounters, VlanEvent, VlanRuntimeStatus, VlanStatusKind};
use crate::vlan_config::{VlanMountPrefs, ensure_subnet_export_allowed_for};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use xp_proxy_core::vlan_wire::{
    ERROR_MEMBERSHIP_BANNED, ERROR_PEER_REVOKED, ERROR_VLAN_REMOVED, VLAN_IDLE_TIMEOUT_SECS,
};
use xp_transport::{SocketProtector, VlanDialError};

/// Tunable backoff and keepalive parameters (shortened only in unit tests).
#[derive(Debug, Clone)]
pub struct VlanManagerTiming {
    pub keepalive_override: Option<Duration>,
    pub idle_timeout: Duration,
    pub refresh_cooldown: Duration,
    pub ban_backoff_min: Duration,
    pub ban_backoff_max: Duration,
    pub transient_backoff_min: Duration,
    pub transient_backoff_max: Duration,
}

impl Default for VlanManagerTiming {
    fn default() -> Self {
        Self {
            keepalive_override: None,
            idle_timeout: Duration::from_secs(VLAN_IDLE_TIMEOUT_SECS),
            refresh_cooldown: Duration::from_secs(30),
            ban_backoff_min: Duration::from_secs(30),
            ban_backoff_max: Duration::from_secs(300),
            transient_backoff_min: Duration::from_secs(1),
            transient_backoff_max: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DialKey {
    cluster_id: String,
    hub_node_id: String,
    user_id: String,
    peer_id: String,
    endpoint_addrs: Vec<(String, String)>,
    virtual_ipv4: Option<String>,
    virtual_ipv6: Option<String>,
}

#[derive(Clone)]
struct DesiredVlan {
    vlan: ProjectedVirtualLan,
    enabled: bool,
    hub_endpoints: Vec<ResolvedHubEndpoint>,
    policy: ParsedVlanPolicy,
    dial_key: DialKey,
    reconnect_gen: u64,
}

struct RunningEntry {
    dial_key: DialKey,
    reconnect_gen: u64,
    desired_tx: watch::Sender<DesiredVlan>,
    router_tx: watch::Sender<RouterConfig>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct SharedState {
    peer_seed: Option<[u8; 32]>,
    protector: Option<Arc<dyn SocketProtector>>,
    dns_upstream: Option<SocketAddr>,
    proxy_dns_policy: BTreeMap<String, Vec<String>>,
    proxy_server_nameserver: Vec<String>,
    default_nameserver: Vec<String>,
    allow_system_fallback: bool,
    desired: BTreeMap<String, DesiredVlan>,
    statuses: BTreeMap<String, StatusSlot>,
    counters: BTreeMap<String, Arc<VlanCounters>>,
    running: BTreeMap<String, RunningEntry>,
    last_refresh_at: BTreeMap<String, Instant>,
}

#[derive(Clone)]
struct StatusSlot {
    status: VlanStatusKind,
    active_endpoint_id: Option<String>,
    assigned_peer_slot_id: Option<u32>,
    payload_mtu: Option<u16>,
    last_error: Option<String>,
}

impl Default for StatusSlot {
    fn default() -> Self {
        Self {
            status: VlanStatusKind::Disconnected,
            active_endpoint_id: None,
            assigned_peer_slot_id: None,
            payload_mtu: None,
            last_error: None,
        }
    }
}

/// Manages one or more Virtual LAN router tasks independently of `ClientRuntime`.
pub struct VlanManager {
    dialer: Arc<dyn VlanHubDialer>,
    allow_subnet_export: bool,
    timing: VlanManagerTiming,
    event_tx: Mutex<Option<mpsc::UnboundedSender<VlanEvent>>>,
    network_wake: watch::Sender<u64>,
    state: Arc<Mutex<SharedState>>,
}

impl VlanManager {
    pub fn new(
        dialer: Arc<dyn VlanHubDialer>,
        allow_subnet_export: bool,
        timing: VlanManagerTiming,
    ) -> Self {
        let (network_wake, _) = watch::channel(0u64);
        Self {
            dialer,
            allow_subnet_export,
            timing,
            event_tx: Mutex::new(None),
            network_wake,
            state: Arc::new(Mutex::new(SharedState::default())),
        }
    }

    pub fn set_event_sender(&self, tx: mpsc::UnboundedSender<VlanEvent>) {
        *self.event_tx.lock().expect("vlan event_tx") = Some(tx);
    }

    pub fn set_peer_seed(&self, seed: Option<[u8; 32]>) {
        self.state.lock().expect("vlan state").peer_seed = seed;
    }

    pub fn set_bootstrap_dns(&self, dns_upstream: Option<SocketAddr>, allow_system_fallback: bool) {
        let mut st = self.state.lock().expect("vlan state");
        st.dns_upstream = dns_upstream;
        st.allow_system_fallback = allow_system_fallback;
    }

    /// Installs the proxy-server DNS policy used to resolve VLAN hub hostnames.
    pub fn set_proxy_dns_policy(
        &self,
        policy: BTreeMap<String, Vec<String>>,
        default_nameserver: Vec<String>,
    ) {
        let mut st = self.state.lock().expect("vlan state");
        st.proxy_dns_policy = policy;
        st.default_nameserver = default_nameserver;
    }

    pub fn set_proxy_server_nameserver(&self, servers: Vec<String>) {
        self.state
            .lock()
            .expect("vlan state")
            .proxy_server_nameserver = servers;
    }

    pub fn notify_network_changed(&self, protector: Option<Arc<dyn SocketProtector>>) {
        self.state.lock().expect("vlan state").protector = protector;
        let next = self.network_wake.borrow().wrapping_add(1);
        let _ = self.network_wake.send(next);
    }

    /// Reconciles projected Virtual LAN memberships and local mount preferences.
    pub fn update_topology(
        &self,
        vlans: &[ProjectedVirtualLan],
        endpoints: &[Endpoint],
        mounts: &BTreeMap<String, VlanMountPrefs>,
        default_enabled: bool,
    ) {
        let mut events = Vec::new();
        let mut to_stop = Vec::new();
        {
            let mut st = self.state.lock().expect("vlan state");
            let mut next_desired = BTreeMap::new();
            for vlan in vlans {
                let enabled = mounts
                    .get(&vlan.vlan_id)
                    .map(|p| p.enabled)
                    .unwrap_or(default_enabled);
                let hub_endpoints: Vec<ResolvedHubEndpoint> = vlan
                    .dialable_hub_endpoints(endpoints)
                    .into_iter()
                    .map(|ep| ResolvedHubEndpoint {
                        endpoint_id: ep.id.clone(),
                        address: ep.server.address.clone(),
                        transport: ep.server.transport.clone(),
                    })
                    .collect();
                let Ok(policy) = ParsedVlanPolicy::from_projected(vlan, self.allow_subnet_export)
                else {
                    if let Some(entry) = st.running.remove(&vlan.vlan_id) {
                        to_stop.push(entry);
                    }
                    set_status_locked(
                        &mut st,
                        &vlan.vlan_id,
                        VlanStatusKind::Error,
                        None,
                        None,
                        None,
                        Some("invalid projected Virtual LAN addresses".into()),
                        &mut events,
                    );
                    continue;
                };
                let dial_key = DialKey {
                    cluster_id: vlan.cluster_id.clone(),
                    hub_node_id: vlan.hub_node_id.clone(),
                    user_id: vlan.user_id.clone(),
                    peer_id: vlan.peer_id.clone(),
                    endpoint_addrs: hub_endpoints
                        .iter()
                        .map(|ep| (ep.endpoint_id.clone(), ep.address.clone()))
                        .collect(),
                    virtual_ipv4: vlan.virtual_ipv4.clone(),
                    virtual_ipv6: vlan.virtual_ipv6.clone(),
                };
                let is_missing_hub = enabled && hub_endpoints.is_empty();
                let mut reconnect_gen = 0u64;
                if !enabled {
                    let was_running = st.running.remove(&vlan.vlan_id);
                    let was_non_disabled = st
                        .statuses
                        .get(&vlan.vlan_id)
                        .is_some_and(|s| s.status != VlanStatusKind::Disabled);
                    let should_unmount = was_running.is_some() || was_non_disabled;
                    if let Some(entry) = was_running {
                        to_stop.push(entry);
                    }
                    set_status_locked(
                        &mut st,
                        &vlan.vlan_id,
                        VlanStatusKind::Disabled,
                        None,
                        None,
                        Some(vlan.payload_mtu),
                        None,
                        &mut events,
                    );
                    if should_unmount {
                        events.push(VlanEvent::RequestUnmount {
                            vlan_id: vlan.vlan_id.clone(),
                            reason: UnmountReason::Disabled,
                        });
                    }
                } else if is_missing_hub {
                    if let Some(entry) = st.running.remove(&vlan.vlan_id) {
                        to_stop.push(entry);
                    }
                    set_status_locked(
                        &mut st,
                        &vlan.vlan_id,
                        VlanStatusKind::MissingHubMembership,
                        None,
                        None,
                        Some(vlan.payload_mtu),
                        Some("missing_hub_membership".into()),
                        &mut events,
                    );
                    events.push(VlanEvent::RequestUnmount {
                        vlan_id: vlan.vlan_id.clone(),
                        reason: UnmountReason::MissingHubMembership,
                    });
                } else {
                    if let Some(existing) = st.running.get_mut(&vlan.vlan_id) {
                        if existing.dial_key != dial_key {
                            existing.reconnect_gen = existing.reconnect_gen.wrapping_add(1);
                            existing.dial_key = dial_key.clone();
                        }
                        reconnect_gen = existing.reconnect_gen;
                        let updated = DesiredVlan {
                            vlan: vlan.clone(),
                            enabled,
                            hub_endpoints: hub_endpoints.clone(),
                            policy: policy.clone(),
                            dial_key: dial_key.clone(),
                            reconnect_gen,
                        };
                        let _ = existing.desired_tx.send(updated);
                        let _ = existing.router_tx.send(RouterConfig {
                            policy: policy.clone(),
                            reconnect_gen,
                        });
                    }
                    st.counters.entry(vlan.vlan_id.clone()).or_default();
                    st.statuses.entry(vlan.vlan_id.clone()).or_default();
                }
                next_desired.insert(
                    vlan.vlan_id.clone(),
                    DesiredVlan {
                        vlan: vlan.clone(),
                        enabled,
                        hub_endpoints,
                        policy,
                        dial_key,
                        reconnect_gen,
                    },
                );
            }

            let removed: Vec<String> = st
                .desired
                .keys()
                .filter(|id| !next_desired.contains_key(*id))
                .cloned()
                .collect();
            for id in removed {
                if let Some(entry) = st.running.remove(&id) {
                    to_stop.push(entry);
                }
                st.statuses.remove(&id);
                st.counters.remove(&id);
                events.push(VlanEvent::RequestUnmount {
                    vlan_id: id,
                    reason: UnmountReason::RemovedFromProjection,
                });
            }
            st.desired = next_desired;
        }
        for entry in to_stop {
            let _ = entry.shutdown_tx.send(true);
            entry.task.abort();
        }
        self.emit_all(events);
    }

    /// Attaches a per-VLAN `PacketIo` (`xpvN`, `utunN`, or test `End`) and starts forwarding.
    pub fn attach_packet_io<P>(&self, vlan_id: &str, io: P) -> Result<()>
    where
        P: PacketIo + Send + 'static,
    {
        let mut old_entry = None;
        let (desired, counters, peer_seed, dns_upstream, allow_system_fallback) = {
            let mut st = self.state.lock().expect("vlan state");
            let desired = st
                .desired
                .get(vlan_id)
                .cloned()
                .with_context(|| format!("unknown virtual_lan '{vlan_id}'"))?;
            anyhow::ensure!(desired.enabled, "virtual_lan '{vlan_id}' is disabled");
            anyhow::ensure!(
                !desired.hub_endpoints.is_empty(),
                "virtual_lan '{vlan_id}' has missing_hub_membership"
            );
            ensure_subnet_export_allowed_for(
                self.allow_subnet_export,
                &desired.vlan.exported_subnets,
            )?;
            let peer_seed = st
                .peer_seed
                .context("virtual_lan peer Ed25519 seed is not configured")?;
            let counters = st.counters.entry(vlan_id.to_owned()).or_default().clone();
            let dns_upstream = st
                .dns_upstream
                .unwrap_or_else(|| "1.1.1.1:53".parse().expect("valid default dns"));
            let allow_system = st.allow_system_fallback;
            if let Some(prev) = st.running.remove(vlan_id) {
                old_entry = Some(prev);
            }
            (desired, counters, peer_seed, dns_upstream, allow_system)
        };
        if let Some(prev) = old_entry {
            let _ = prev.shutdown_tx.send(true);
            prev.task.abort();
        }
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (desired_tx, desired_rx) = watch::channel(desired.clone());
        let (router_tx, router_rx) = watch::channel(RouterConfig {
            policy: desired.policy.clone(),
            reconnect_gen: desired.reconnect_gen,
        });
        let network_rx = self.network_wake.subscribe();
        let state = self.state.clone();
        let dialer = self.dialer.clone();
        let timing = self.timing.clone();
        let event_tx = self.event_tx.lock().expect("vlan event_tx").clone();
        let vlan_id_owned = vlan_id.to_owned();
        let dial_key = desired.dial_key.clone();
        let reconnect_gen = desired.reconnect_gen;
        let task = tokio::spawn(run_vlan_supervisor(SupervisorArgs {
            vlan_id: vlan_id_owned.clone(),
            desired_rx,
            router_rx,
            peer_seed,
            dns_upstream,
            allow_system_fallback,
            io,
            dialer,
            counters,
            state: state.clone(),
            timing,
            event_tx,
            shutdown_rx,
            network_rx,
        }));
        self.state.lock().expect("vlan state").running.insert(
            vlan_id_owned,
            RunningEntry {
                dial_key,
                reconnect_gen,
                desired_tx,
                router_tx,
                shutdown_tx,
                task,
            },
        );
        Ok(())
    }

    /// Detaches and stops one Virtual LAN runner without touching others.
    pub fn detach_packet_io(&self, vlan_id: &str) {
        let entry = self
            .state
            .lock()
            .expect("vlan state")
            .running
            .remove(vlan_id);
        if let Some(entry) = entry {
            let _ = entry.shutdown_tx.send(true);
            entry.task.abort();
        }
    }

    /// Returns a snapshot of every projected Virtual LAN's runtime status and counters.
    pub fn statuses(&self) -> Vec<VlanRuntimeStatus> {
        let st = self.state.lock().expect("vlan state");
        st.desired
            .keys()
            .map(|id| {
                let slot = st.statuses.get(id).cloned().unwrap_or_default();
                let counters = st.counters.get(id).cloned().unwrap_or_default();
                counters.snapshot(
                    id.clone(),
                    slot.status,
                    slot.active_endpoint_id,
                    slot.assigned_peer_slot_id,
                    slot.payload_mtu,
                    slot.last_error,
                )
            })
            .collect()
    }

    /// Stops every active Virtual LAN task cleanly.
    pub async fn shutdown(&self) {
        let entries: Vec<RunningEntry> = {
            let mut st = self.state.lock().expect("vlan state");
            std::mem::take(&mut st.running).into_values().collect()
        };
        for entry in entries {
            let _ = entry.shutdown_tx.send(true);
            let _ = entry.task.await;
        }
    }

    fn emit_all(&self, events: Vec<VlanEvent>) {
        if events.is_empty() {
            return;
        }
        let tx = self.event_tx.lock().expect("vlan event_tx").clone();
        if let Some(tx) = tx {
            for event in events {
                let _ = tx.send(event);
            }
        }
    }
}

struct SupervisorArgs<P> {
    vlan_id: String,
    desired_rx: watch::Receiver<DesiredVlan>,
    router_rx: watch::Receiver<RouterConfig>,
    peer_seed: [u8; 32],
    dns_upstream: SocketAddr,
    allow_system_fallback: bool,
    io: P,
    dialer: Arc<dyn VlanHubDialer>,
    counters: Arc<VlanCounters>,
    state: Arc<Mutex<SharedState>>,
    timing: VlanManagerTiming,
    event_tx: Option<mpsc::UnboundedSender<VlanEvent>>,
    shutdown_rx: watch::Receiver<bool>,
    network_rx: watch::Receiver<u64>,
}

async fn resolve_vlan_upstream(
    state: &Arc<Mutex<SharedState>>,
    endpoint: &ResolvedHubEndpoint,
    fallback: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> SocketAddr {
    let Ok((host, _)) = crate::config::split_host_port(&endpoint.address) else {
        return fallback;
    };
    if host.parse::<std::net::IpAddr>().is_ok() {
        return fallback;
    }
    let (mut candidates, defaults) = {
        let st = state.lock().expect("vlan state");
        let mut candidates = st
            .proxy_dns_policy
            .iter()
            .find(|(pattern, _)| crate::dns_plan::domain_matches(pattern, &host))
            .map(|(_, servers)| servers.clone())
            .unwrap_or_default();
        candidates.extend(st.proxy_server_nameserver.iter().cloned());
        (candidates, st.default_nameserver.clone())
    };
    for raw in candidates.drain(..) {
        let Some(server) = crate::dns_plan::parse_server(&raw) else {
            continue;
        };
        if let Ok(ip) = server.host.parse::<std::net::IpAddr>() {
            return SocketAddr::new(ip, server.port);
        }
        for bootstrap in &defaults {
            let Ok(bootstrap) = bootstrap.trim().parse::<SocketAddr>() else {
                continue;
            };
            if let Ok(addresses) =
                crate::dns::resolve_host_protected(&server.host, bootstrap, protector).await
                && let Some(ip) = addresses.first()
            {
                return SocketAddr::new(*ip, server.port);
            }
        }
    }
    fallback
}

async fn run_vlan_supervisor<P: PacketIo + Send + 'static>(mut args: SupervisorArgs<P>) {
    let mut consecutive_auth_reject_rounds = 0u32;
    let mut transient_backoff = args.timing.transient_backoff_min;
    let mut ban_backoff = args.timing.ban_backoff_min;

    loop {
        if *args.shutdown_rx.borrow() {
            break;
        }
        let current = args.desired_rx.borrow_and_update().clone();
        let protector = args.state.lock().expect("vlan state").protector.clone();
        update_status(
            &args.state,
            &args.event_tx,
            &args.vlan_id,
            VlanStatusKind::Connecting,
            None,
            None,
            Some(current.policy.payload_mtu),
            None,
        );

        let mut all_outer_rejected = !current.hub_endpoints.is_empty();
        let mut last_err = None;
        let mut saw_protect_err = false;
        let mut terminal_reason = None;
        let mut banned_by_hub = false;
        let mut connected_once = false;
        let mut reconfigure = false;

        for endpoint in &current.hub_endpoints {
            if *args.shutdown_rx.borrow() {
                return;
            }
            let ctx = HandshakeContext {
                cluster_id: current.vlan.cluster_id.clone(),
                hub_node_id: current.vlan.hub_node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
                vlan_id: args.vlan_id.clone(),
                user_id: current.vlan.user_id.clone(),
            };
            let dns_upstream = resolve_vlan_upstream(
                &args.state,
                endpoint,
                args.dns_upstream,
                protector.as_deref(),
            )
            .await;
            let result = perform_client_handshake(
                args.dialer.as_ref(),
                endpoint,
                &ctx,
                &args.peer_seed,
                protector.clone(),
                dns_upstream,
                args.allow_system_fallback,
            )
            .await;
            match result {
                Ok((stream, ready)) => {
                    connected_once = true;
                    all_outer_rejected = false;
                    consecutive_auth_reject_rounds = 0;
                    transient_backoff = args.timing.transient_backoff_min;
                    ban_backoff = args.timing.ban_backoff_min;
                    update_status(
                        &args.state,
                        &args.event_tx,
                        &args.vlan_id,
                        VlanStatusKind::Connected,
                        Some(endpoint.endpoint_id.clone()),
                        Some(ready.assigned_peer_slot_id),
                        Some(ready.payload_mtu.min(current.policy.payload_mtu)),
                        None,
                    );
                    let outcome = run_authenticated_session(
                        &mut args.io,
                        stream,
                        ready,
                        &mut args.router_rx,
                        &args.counters,
                        &mut args.shutdown_rx,
                        SessionTiming {
                            keepalive_override: args.timing.keepalive_override,
                            idle_timeout: args.timing.idle_timeout,
                        },
                    )
                    .await;
                    match outcome {
                        SessionOutcome::Shutdown => return,
                        SessionOutcome::Reconfigure => {
                            reconfigure = true;
                            break;
                        }
                        SessionOutcome::HubClosed(reason)
                            if reason == ERROR_PEER_REVOKED || reason == ERROR_VLAN_REMOVED =>
                        {
                            terminal_reason = Some(reason);
                            break;
                        }
                        SessionOutcome::HubClosed(reason) if reason == ERROR_MEMBERSHIP_BANNED => {
                            banned_by_hub = true;
                            last_err = Some(reason);
                            break;
                        }
                        SessionOutcome::HubClosed(reason) => {
                            last_err = Some(reason);
                        }
                        SessionOutcome::IdleTimeout => {
                            last_err = Some("idle_timeout".into());
                        }
                        SessionOutcome::StreamEnded(err) => {
                            last_err = Some(err);
                        }
                    }
                }
                Err(HandshakeError::Dial(VlanDialError::OuterAuthRejected(msg))) => {
                    last_err = Some(format!("outer_auth_rejected: {msg}"));
                }
                Err(HandshakeError::Dial(VlanDialError::Protect(msg))) => {
                    all_outer_rejected = false;
                    saw_protect_err = true;
                    last_err = Some(format!("socket_protect_failed: {msg}"));
                    break;
                }
                Err(HandshakeError::HubClose(reason))
                    if reason == ERROR_PEER_REVOKED || reason == ERROR_VLAN_REMOVED =>
                {
                    all_outer_rejected = false;
                    terminal_reason = Some(reason);
                    break;
                }
                Err(HandshakeError::HubClose(reason)) if reason == ERROR_MEMBERSHIP_BANNED => {
                    all_outer_rejected = false;
                    banned_by_hub = true;
                    last_err = Some(reason);
                    break;
                }
                Err(err) => {
                    all_outer_rejected = false;
                    last_err = Some(err.to_string());
                }
            }
        }

        if reconfigure {
            continue;
        }

        if let Some(code) = terminal_reason {
            let reason = if code == ERROR_VLAN_REMOVED {
                UnmountReason::VlanRemoved
            } else {
                UnmountReason::PeerRevoked
            };
            update_status(
                &args.state,
                &args.event_tx,
                &args.vlan_id,
                VlanStatusKind::Revoked,
                None,
                None,
                Some(current.policy.payload_mtu),
                Some(code),
            );
            emit_event(
                &args.event_tx,
                VlanEvent::RequestUnmount {
                    vlan_id: args.vlan_id.clone(),
                    reason,
                },
            );
            maybe_emit_refresh(
                &args.state,
                &args.event_tx,
                &args.vlan_id,
                reason,
                args.timing.refresh_cooldown,
            );
            return;
        }

        let sleep_dur = if banned_by_hub {
            consecutive_auth_reject_rounds = 0;
            update_status(
                &args.state,
                &args.event_tx,
                &args.vlan_id,
                VlanStatusKind::BannedBackoff,
                None,
                None,
                Some(current.policy.payload_mtu),
                last_err,
            );
            emit_event(
                &args.event_tx,
                VlanEvent::RequestUnmount {
                    vlan_id: args.vlan_id.clone(),
                    reason: UnmountReason::MembershipBanned,
                },
            );
            maybe_emit_refresh(
                &args.state,
                &args.event_tx,
                &args.vlan_id,
                UnmountReason::MembershipBanned,
                args.timing.refresh_cooldown,
            );
            let wait = ban_backoff;
            ban_backoff = (ban_backoff * 2).min(args.timing.ban_backoff_max);
            wait
        } else if !connected_once && all_outer_rejected {
            consecutive_auth_reject_rounds = consecutive_auth_reject_rounds.saturating_add(1);
            if consecutive_auth_reject_rounds >= 2 {
                update_status(
                    &args.state,
                    &args.event_tx,
                    &args.vlan_id,
                    VlanStatusKind::BannedBackoff,
                    None,
                    None,
                    Some(current.policy.payload_mtu),
                    last_err,
                );
                emit_event(
                    &args.event_tx,
                    VlanEvent::RequestUnmount {
                        vlan_id: args.vlan_id.clone(),
                        reason: UnmountReason::OuterAuthRejected,
                    },
                );
                maybe_emit_refresh(
                    &args.state,
                    &args.event_tx,
                    &args.vlan_id,
                    UnmountReason::OuterAuthRejected,
                    args.timing.refresh_cooldown,
                );
                let wait = ban_backoff;
                ban_backoff = (ban_backoff * 2).min(args.timing.ban_backoff_max);
                wait
            } else {
                update_status(
                    &args.state,
                    &args.event_tx,
                    &args.vlan_id,
                    VlanStatusKind::Error,
                    None,
                    None,
                    Some(current.policy.payload_mtu),
                    last_err,
                );
                let wait = transient_backoff;
                transient_backoff = (transient_backoff * 2).min(args.timing.transient_backoff_max);
                wait
            }
        } else {
            consecutive_auth_reject_rounds = 0;
            let status = if saw_protect_err {
                VlanStatusKind::Error
            } else {
                VlanStatusKind::Disconnected
            };
            update_status(
                &args.state,
                &args.event_tx,
                &args.vlan_id,
                status,
                None,
                None,
                Some(current.policy.payload_mtu),
                last_err,
            );
            let wait = transient_backoff;
            transient_backoff = (transient_backoff * 2).min(args.timing.transient_backoff_max);
            wait
        };

        tokio::select! {
            changed = args.shutdown_rx.changed() => {
                if changed.is_err() || *args.shutdown_rx.borrow() {
                    return;
                }
            }
            _ = args.network_rx.changed() => {}
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn set_status_locked(
    st: &mut SharedState,
    vlan_id: &str,
    status: VlanStatusKind,
    active_endpoint_id: Option<String>,
    assigned_peer_slot_id: Option<u32>,
    payload_mtu: Option<u16>,
    last_error: Option<String>,
    events: &mut Vec<VlanEvent>,
) {
    let changed = st
        .statuses
        .get(vlan_id)
        .is_none_or(|prev| prev.status != status);
    st.statuses.insert(
        vlan_id.to_owned(),
        StatusSlot {
            status,
            active_endpoint_id,
            assigned_peer_slot_id,
            payload_mtu,
            last_error,
        },
    );
    if changed {
        events.push(VlanEvent::StateChanged {
            vlan_id: vlan_id.to_owned(),
            status,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn update_status(
    state: &Arc<Mutex<SharedState>>,
    event_tx: &Option<mpsc::UnboundedSender<VlanEvent>>,
    vlan_id: &str,
    status: VlanStatusKind,
    active_endpoint_id: Option<String>,
    assigned_peer_slot_id: Option<u32>,
    payload_mtu: Option<u16>,
    last_error: Option<String>,
) {
    let mut events = Vec::new();
    {
        let mut st = state.lock().expect("vlan state");
        set_status_locked(
            &mut st,
            vlan_id,
            status,
            active_endpoint_id,
            assigned_peer_slot_id,
            payload_mtu,
            last_error,
            &mut events,
        );
    }
    if let Some(tx) = event_tx {
        for ev in events {
            let _ = tx.send(ev);
        }
    }
}

fn emit_event(event_tx: &Option<mpsc::UnboundedSender<VlanEvent>>, event: VlanEvent) {
    if let Some(tx) = event_tx {
        let _ = tx.send(event);
    }
}

fn maybe_emit_refresh(
    state: &Arc<Mutex<SharedState>>,
    event_tx: &Option<mpsc::UnboundedSender<VlanEvent>>,
    vlan_id: &str,
    reason: UnmountReason,
    cooldown: Duration,
) {
    let should_emit = {
        let mut st = state.lock().expect("vlan state");
        let now = Instant::now();
        match st.last_refresh_at.get(vlan_id) {
            Some(prev) if now.duration_since(*prev) < cooldown => false,
            _ => {
                st.last_refresh_at.insert(vlan_id.to_owned(), now);
                true
            }
        }
    };
    if should_emit {
        emit_event(
            event_tx,
            VlanEvent::RefreshRequested {
                vlan_id: vlan_id.to_owned(),
                reason,
            },
        );
    }
}
