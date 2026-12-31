//! Platform-agnostic Virtual LAN L3 router, Hub dial/handshake, and lifecycle manager.
//!
//! Each active Virtual LAN owns an independent `PacketIo` (`utunN` / `xpvN` / memory `End`)
//! and never enters `smoltcp`, preserving full TCP, UDP, and real ICMP semantics.

pub mod demux;
pub mod dial;
pub mod icmp;
pub mod manager;
pub mod router;
pub mod tcp_dial;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

/// High-level runtime status reported per Virtual LAN to the daemon and UI shells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VlanStatusKind {
    Disabled,
    Disconnected,
    Connecting,
    Connected,
    MissingHubMembership,
    Revoked,
    BannedBackoff,
    Error,
}

/// Reason a host adapter should tear down a Virtual LAN interface and its routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnmountReason {
    PeerRevoked,
    VlanRemoved,
    MembershipBanned,
    OuterAuthRejected,
    MissingHubMembership,
    Disabled,
    RemovedFromProjection,
}

/// Snapshot of one Virtual LAN's live state and packet diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VlanRuntimeStatus {
    pub vlan_id: String,
    pub status: VlanStatusKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_endpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_peer_slot_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_mtu: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub rpf_dropped: u64,
    pub invalid_dropped: u64,
    pub mtu_icmp_sent: u64,
}

/// Events emitted by [`manager::VlanManager`] to host supervisors (daemon or Slint shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VlanEvent {
    StateChanged {
        vlan_id: String,
        status: VlanStatusKind,
    },
    RequestUnmount {
        vlan_id: String,
        reason: UnmountReason,
    },
    RefreshRequested {
        vlan_id: String,
        reason: UnmountReason,
    },
}

/// Atomic per-VLAN diagnostic counters shared with the router task.
#[derive(Debug, Default)]
pub struct VlanCounters {
    pub tx_packets: AtomicU64,
    pub rx_packets: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub rpf_dropped: AtomicU64,
    pub invalid_dropped: AtomicU64,
    pub mtu_icmp_sent: AtomicU64,
}

impl VlanCounters {
    pub fn snapshot(
        &self,
        vlan_id: String,
        status: VlanStatusKind,
        active_endpoint_id: Option<String>,
        assigned_peer_slot_id: Option<u32>,
        payload_mtu: Option<u16>,
        last_error: Option<String>,
    ) -> VlanRuntimeStatus {
        VlanRuntimeStatus {
            vlan_id,
            status,
            active_endpoint_id,
            assigned_peer_slot_id,
            payload_mtu,
            last_error,
            tx_packets: self.tx_packets.load(Ordering::Relaxed),
            rx_packets: self.rx_packets.load(Ordering::Relaxed),
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            rpf_dropped: self.rpf_dropped.load(Ordering::Relaxed),
            invalid_dropped: self.invalid_dropped.load(Ordering::Relaxed),
            mtu_icmp_sent: self.mtu_icmp_sent.load(Ordering::Relaxed),
        }
    }
}
