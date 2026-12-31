//! Atomic committed-snapshot Hub registry, LPM forwarding, RPF and bounded peer queues.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

use arc_swap::ArcSwap;
use bytes::Bytes;
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use tokio::sync::Notify;
use uuid::Uuid;
use xp_proxy_core::{
    ProxySnapshot,
    control_vlan::{VirtualLanPeerSnapshot, VirtualLanSnapshot},
    vlan_auth::{VLAN_KEY_LEN, decode_key_b64},
    vlan_wire::{
        ERROR_MEMBERSHIP_BANNED, ERROR_PEER_REVOKED, ERROR_VLAN_REMOVED, inspect_ip_packet,
    },
};

use crate::traffic::TrafficScope;

pub(crate) const MAX_PEER_QUEUE_FRAMES: usize = 256;
pub(crate) const MAX_PEER_QUEUE_BYTES: usize = 512 * 1024;
const MAX_PENDING_PONGS: usize = 4;

#[derive(Default)]
pub(crate) struct VlanHubMetrics {
    pub(crate) rpf_dropped: AtomicU64,
    pub(crate) malformed_dropped: AtomicU64,
    pub(crate) no_route_dropped: AtomicU64,
    pub(crate) peer_offline_dropped: AtomicU64,
    pub(crate) queue_drop_oldest: AtomicU64,
    pub(crate) l3_forwarded_frames: AtomicU64,
    pub(crate) l3_forwarded_bytes: AtomicU64,
}

#[derive(Debug, Clone)]
pub(crate) struct HandshakeAdmission {
    pub(crate) cluster_id: String,
    pub(crate) hub_node_id: String,
    pub(crate) payload_mtu: u16,
}

#[derive(Default)]
struct CommittedHubSnapshot {
    cluster_id: String,
    node_id: String,
    users_by_uuid: HashMap<Uuid, String>,
    memberships: HashSet<(String, String)>,
    vlans: HashMap<String, CompiledVlan>,
}

struct CompiledVlan {
    payload_mtu: u16,
    peers_by_key: HashMap<[u8; VLAN_KEY_LEN], CompiledPeer>,
    ipv4_routes: Vec<(Ipv4Net, [u8; VLAN_KEY_LEN])>,
    ipv6_routes: Vec<(Ipv6Net, [u8; VLAN_KEY_LEN])>,
}

struct CompiledPeer {
    user_id: String,
    virtual_ipv4: Option<Ipv4Addr>,
    virtual_ipv6: Option<Ipv6Addr>,
    exported_v4: Vec<Ipv4Net>,
    exported_v6: Vec<Ipv6Net>,
}

impl CompiledPeer {
    fn allows_source(&self, src: IpAddr) -> bool {
        match src {
            IpAddr::V4(ip) => {
                self.virtual_ipv4 == Some(ip)
                    || self.exported_v4.iter().any(|net| net.contains(&ip))
            }
            IpAddr::V6(ip) => {
                self.virtual_ipv6 == Some(ip)
                    || self.exported_v6.iter().any(|net| net.contains(&ip))
            }
        }
    }
}

impl CompiledVlan {
    fn compile(snapshot: &VirtualLanSnapshot) -> Option<Self> {
        let mut peers_by_key = HashMap::new();
        let mut ipv4_routes = Vec::new();
        let mut ipv6_routes = Vec::new();
        for peer in &snapshot.peers {
            let (key, compiled) = compile_peer(peer)?;
            if let Some(ip) = compiled.virtual_ipv4 {
                ipv4_routes.push((Ipv4Net::from(ip), key));
            }
            if let Some(ip) = compiled.virtual_ipv6 {
                ipv6_routes.push((Ipv6Net::from(ip), key));
            }
            for net in &compiled.exported_v4 {
                ipv4_routes.push((*net, key));
            }
            for net in &compiled.exported_v6 {
                ipv6_routes.push((*net, key));
            }
            peers_by_key.insert(key, compiled);
        }
        ipv4_routes.sort_by_key(|entry| std::cmp::Reverse(entry.0.prefix_len()));
        ipv6_routes.sort_by_key(|entry| std::cmp::Reverse(entry.0.prefix_len()));
        Some(Self {
            payload_mtu: snapshot.payload_mtu,
            peers_by_key,
            ipv4_routes,
            ipv6_routes,
        })
    }

    fn lookup_dst(&self, dst: IpAddr) -> Option<[u8; VLAN_KEY_LEN]> {
        match dst {
            IpAddr::V4(ip) => self
                .ipv4_routes
                .iter()
                .find(|(net, _)| net.contains(&ip))
                .map(|(_, key)| *key),
            IpAddr::V6(ip) => self
                .ipv6_routes
                .iter()
                .find(|(net, _)| net.contains(&ip))
                .map(|(_, key)| *key),
        }
    }
}

fn compile_peer(peer: &VirtualLanPeerSnapshot) -> Option<([u8; VLAN_KEY_LEN], CompiledPeer)> {
    let key = decode_key_b64(&peer.public_key).ok()?;
    let virtual_ipv4 = peer
        .virtual_ipv4
        .as_deref()
        .map(|raw| raw.parse::<Ipv4Addr>())
        .transpose()
        .ok()?;
    let virtual_ipv6 = peer
        .virtual_ipv6
        .as_deref()
        .map(|raw| raw.parse::<Ipv6Addr>())
        .transpose()
        .ok()?;
    let mut exported_v4 = Vec::new();
    let mut exported_v6 = Vec::new();
    for raw in &peer.exported_subnets {
        match raw.parse::<IpNet>().ok()? {
            IpNet::V4(net) => exported_v4.push(net),
            IpNet::V6(net) => exported_v6.push(net),
        }
    }
    Some((
        key,
        CompiledPeer {
            user_id: peer.user_id.clone(),
            virtual_ipv4,
            virtual_ipv6,
            exported_v4,
            exported_v6,
        },
    ))
}

impl CommittedHubSnapshot {
    fn from_snapshot(snapshot: &ProxySnapshot) -> Self {
        let mut users_by_uuid = HashMap::new();
        for user in &snapshot.users {
            if !user.user_id.is_empty()
                && let Ok(uuid) = Uuid::parse_str(&user.uuid)
            {
                users_by_uuid.insert(uuid, user.user_id.clone());
            }
        }
        let memberships = snapshot
            .memberships
            .iter()
            .map(|m| (m.user_id.clone(), m.endpoint_id.clone()))
            .collect();
        let mut vlans = HashMap::new();
        for vlan in &snapshot.virtual_lans {
            if let Some(compiled) = CompiledVlan::compile(vlan) {
                vlans.insert(vlan.vlan_id.clone(), compiled);
            }
        }
        Self {
            cluster_id: snapshot.cluster_id.clone(),
            node_id: snapshot.node_id.clone(),
            users_by_uuid,
            memberships,
            vlans,
        }
    }

    fn check_admission(
        &self,
        vlan_id: &str,
        peer_key: &[u8; VLAN_KEY_LEN],
        user_id: &str,
        endpoint_id: &str,
    ) -> Result<(HandshakeAdmission, Option<Ipv4Addr>, Option<Ipv6Addr>), &'static str> {
        let vlan = self.vlans.get(vlan_id).ok_or(ERROR_VLAN_REMOVED)?;
        let peer = vlan.peers_by_key.get(peer_key).ok_or(ERROR_PEER_REVOKED)?;
        if peer.user_id != user_id {
            return Err(ERROR_PEER_REVOKED);
        }
        if !self
            .memberships
            .contains(&(user_id.to_string(), endpoint_id.to_string()))
        {
            return Err(ERROR_MEMBERSHIP_BANNED);
        }
        Ok((
            HandshakeAdmission {
                cluster_id: self.cluster_id.clone(),
                hub_node_id: self.node_id.clone(),
                payload_mtu: vlan.payload_mtu,
            },
            peer.virtual_ipv4,
            peer.virtual_ipv6,
        ))
    }
}

pub(crate) struct QueuedL3Packet {
    pub(crate) src_slot: u32,
    pub(crate) dst_slot: u32,
    pub(crate) payload: Bytes,
    pub(crate) src_scope: TrafficScope,
}

pub(crate) enum OutboundCommand {
    ErrorClose(&'static str),
    CloseSilent,
    Pong(u64),
    Ping(u64),
    L3Packet(QueuedL3Packet),
}

enum TerminalState {
    ErrorClose(&'static str),
    CloseSilent,
}

struct QueueInner {
    terminal: Option<TerminalState>,
    pending_pongs: VecDeque<u64>,
    pending_ping: Option<u64>,
    packets: VecDeque<QueuedL3Packet>,
    queued_bytes: usize,
}

pub(crate) struct PeerOutboundQueue {
    inner: Mutex<QueueInner>,
    notify: Notify,
    metrics: Arc<VlanHubMetrics>,
}

impl PeerOutboundQueue {
    fn new(metrics: Arc<VlanHubMetrics>) -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                terminal: None,
                pending_pongs: VecDeque::new(),
                pending_ping: None,
                packets: VecDeque::new(),
                queued_bytes: 0,
            }),
            notify: Notify::new(),
            metrics,
        }
    }

    pub(crate) fn push_l3_packet(&self, packet: QueuedL3Packet) {
        let len = packet.payload.len();
        if len > MAX_PEER_QUEUE_BYTES {
            self.metrics
                .malformed_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.terminal.is_some() {
                return;
            }
            while inner.packets.len() >= MAX_PEER_QUEUE_FRAMES
                || inner.queued_bytes + len > MAX_PEER_QUEUE_BYTES
            {
                let Some(evicted) = inner.packets.pop_front() else {
                    break;
                };
                inner.queued_bytes = inner.queued_bytes.saturating_sub(evicted.payload.len());
                self.metrics
                    .queue_drop_oldest
                    .fetch_add(1, Ordering::Relaxed);
            }
            inner.queued_bytes += len;
            inner.packets.push_back(packet);
        }
        self.notify.notify_one();
    }

    pub(crate) fn push_pong(&self, token: u64) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.terminal.is_some() {
                return;
            }
            if inner.pending_pongs.len() >= MAX_PENDING_PONGS {
                inner.pending_pongs.pop_front();
            }
            inner.pending_pongs.push_back(token);
        }
        self.notify.notify_one();
    }

    pub(crate) fn push_ping(&self, token: u64) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.terminal.is_some() {
                return;
            }
            inner.pending_ping = Some(token);
        }
        self.notify.notify_one();
    }

    pub(crate) fn close_with_error(&self, reason: &'static str) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.terminal.is_some() {
                return;
            }
            inner.terminal = Some(TerminalState::ErrorClose(reason));
            inner.packets.clear();
            inner.queued_bytes = 0;
        }
        self.notify.notify_waiters();
    }

    pub(crate) fn close_silent(&self) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.terminal.is_some() {
                return;
            }
            inner.terminal = Some(TerminalState::CloseSilent);
            inner.packets.clear();
            inner.queued_bytes = 0;
        }
        self.notify.notify_waiters();
    }

    pub(crate) async fn next_command(&self) -> OutboundCommand {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(terminal) = inner.terminal.take() {
                    return match terminal {
                        TerminalState::ErrorClose(reason) => OutboundCommand::ErrorClose(reason),
                        TerminalState::CloseSilent => OutboundCommand::CloseSilent,
                    };
                }
                if let Some(token) = inner.pending_pongs.pop_front() {
                    return OutboundCommand::Pong(token);
                }
                if let Some(token) = inner.pending_ping.take() {
                    return OutboundCommand::Ping(token);
                }
                if let Some(packet) = inner.packets.pop_front() {
                    inner.queued_bytes = inner.queued_bytes.saturating_sub(packet.payload.len());
                    return OutboundCommand::L3Packet(packet);
                }
            }
            notified.await;
        }
    }
}

struct LivePeerHandle {
    session_id: u64,
    slot_id: u32,
    user_id: String,
    endpoint_id: String,
    payload_mtu: u16,
    virtual_ipv4: Option<Ipv4Addr>,
    virtual_ipv6: Option<Ipv6Addr>,
    queue: Arc<PeerOutboundQueue>,
}

pub(crate) struct RegisteredSession {
    pub(crate) session_id: u64,
    pub(crate) slot_id: u32,
    pub(crate) payload_mtu: u16,
    pub(crate) queue: Arc<PeerOutboundQueue>,
}

/// Process-wide Hub forwarding state backed by a committed-only `ArcSwap` snapshot.
pub(crate) struct VlanHubRegistry {
    committed: ArcSwap<CommittedHubSnapshot>,
    sessions: Mutex<HashMap<(String, [u8; VLAN_KEY_LEN]), LivePeerHandle>>,
    next_slot: AtomicU32,
    next_session_id: AtomicU64,
    metrics: Arc<VlanHubMetrics>,
}

impl VlanHubRegistry {
    pub(crate) fn new() -> Self {
        Self {
            committed: ArcSwap::from_pointee(CommittedHubSnapshot::default()),
            sessions: Mutex::new(HashMap::new()),
            next_slot: AtomicU32::new(1),
            next_session_id: AtomicU64::new(1),
            metrics: Arc::new(VlanHubMetrics::default()),
        }
    }

    pub(crate) fn metrics(&self) -> &VlanHubMetrics {
        &self.metrics
    }

    /// Authorizes an outer VLESS `0x04` request strictly against the committed snapshot.
    pub(crate) fn authorize_vless_outer(&self, uuid: &Uuid, endpoint_id: &str) -> Option<String> {
        let committed = self.committed.load();
        let user_id = committed.users_by_uuid.get(uuid)?;
        if !committed
            .memberships
            .contains(&(user_id.clone(), endpoint_id.to_string()))
        {
            return None;
        }
        Some(user_id.clone())
    }

    pub(crate) fn check_peer_admission(
        &self,
        vlan_id: &str,
        peer_key: &[u8; VLAN_KEY_LEN],
        user_id: &str,
        endpoint_id: &str,
    ) -> Result<HandshakeAdmission, &'static str> {
        self.committed
            .load()
            .check_admission(vlan_id, peer_key, user_id, endpoint_id)
            .map(|(admission, _, _)| admission)
    }

    fn alloc_slot(&self) -> u32 {
        loop {
            let slot = self.next_slot.fetch_add(1, Ordering::Relaxed);
            if slot != 0 {
                return slot;
            }
        }
    }

    /// Re-verifies against the committed snapshot and atomically installs the peer session.
    pub(crate) fn register_session(
        &self,
        vlan_id: &str,
        peer_key: [u8; VLAN_KEY_LEN],
        user_id: &str,
        endpoint_id: &str,
    ) -> Result<RegisteredSession, &'static str> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let (admission, virtual_ipv4, virtual_ipv6) =
            self.committed
                .load()
                .check_admission(vlan_id, &peer_key, user_id, endpoint_id)?;
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let slot_id = self.alloc_slot();
        let queue = Arc::new(PeerOutboundQueue::new(self.metrics.clone()));
        let handle = LivePeerHandle {
            session_id,
            slot_id,
            user_id: user_id.to_string(),
            endpoint_id: endpoint_id.to_string(),
            payload_mtu: admission.payload_mtu,
            virtual_ipv4,
            virtual_ipv6,
            queue: queue.clone(),
        };
        if let Some(previous) = sessions.insert((vlan_id.to_string(), peer_key), handle) {
            previous.queue.close_silent();
        }
        Ok(RegisteredSession {
            session_id,
            slot_id,
            payload_mtu: admission.payload_mtu,
            queue,
        })
    }

    pub(crate) fn unregister_session(
        &self,
        vlan_id: &str,
        peer_key: &[u8; VLAN_KEY_LEN],
        session_id: u64,
    ) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let key = (vlan_id.to_string(), *peer_key);
        if sessions
            .get(&key)
            .is_some_and(|handle| handle.session_id == session_id)
        {
            sessions.remove(&key);
        }
    }

    pub(crate) fn forward_l3_packet(
        &self,
        vlan_id: &str,
        src_key: &[u8; VLAN_KEY_LEN],
        src_slot: u32,
        src_scope: &TrafficScope,
        payload: Bytes,
    ) {
        let committed = self.committed.load();
        let Some(vlan) = committed.vlans.get(vlan_id) else {
            self.metrics
                .no_route_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        if payload.len() > usize::from(vlan.payload_mtu) {
            self.metrics
                .malformed_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Ok(summary) = inspect_ip_packet(&payload) else {
            self.metrics
                .malformed_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(src_peer) = vlan.peers_by_key.get(src_key) else {
            self.metrics.rpf_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if !src_peer.allows_source(summary.src) {
            self.metrics.rpf_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(dst_key) = vlan.lookup_dst(summary.dst) else {
            self.metrics
                .no_route_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        if dst_key == *src_key {
            self.metrics
                .no_route_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let target = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .get(&(vlan_id.to_string(), dst_key))
                .map(|handle| (handle.slot_id, handle.queue.clone()))
        };
        let Some((dst_slot, dst_queue)) = target else {
            self.metrics
                .peer_offline_dropped
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        dst_queue.push_l3_packet(QueuedL3Packet {
            src_slot,
            dst_slot,
            payload,
            src_scope: src_scope.clone(),
        });
    }

    /// Installs a newly committed snapshot and actively terminates disqualified live sessions.
    ///
    /// Callers MUST invoke this strictly after `GenerationManager::activate()` / `rollback()`.
    pub(crate) fn reconcile_snapshot(&self, snapshot: &ProxySnapshot) {
        let next = Arc::new(CommittedHubSnapshot::from_snapshot(snapshot));
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        self.committed.store(next.clone());
        sessions.retain(|(vlan_id, peer_key), handle| {
            let Some(vlan) = next.vlans.get(vlan_id) else {
                handle.queue.close_with_error(ERROR_VLAN_REMOVED);
                return false;
            };
            let Some(peer) = vlan.peers_by_key.get(peer_key) else {
                handle.queue.close_with_error(ERROR_PEER_REVOKED);
                return false;
            };
            if peer.user_id != handle.user_id {
                handle.queue.close_with_error(ERROR_PEER_REVOKED);
                return false;
            }
            if !next
                .memberships
                .contains(&(handle.user_id.clone(), handle.endpoint_id.clone()))
            {
                handle.queue.close_with_error(ERROR_MEMBERSHIP_BANNED);
                return false;
            }
            if vlan.payload_mtu != handle.payload_mtu
                || peer.virtual_ipv4 != handle.virtual_ipv4
                || peer.virtual_ipv6 != handle.virtual_ipv6
            {
                handle.queue.close_silent();
                return false;
            }
            true
        });
    }

    pub(crate) fn clear_all(&self) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        self.committed
            .store(Arc::new(CommittedHubSnapshot::default()));
        for (_, handle) in sessions.drain() {
            handle.queue.close_silent();
        }
    }
}
