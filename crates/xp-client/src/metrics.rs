//! Counters shared by the data plane and the control endpoint.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Process-wide counters. Every field is monotonic except the active gauge.
#[derive(Debug)]
pub struct Metrics {
    started: Instant,
    pub connections_active: AtomicU64,
    pub connections_total: AtomicU64,
    pub bytes_from_lan: AtomicU64,
    pub bytes_to_lan: AtomicU64,
    pub dns_queries: AtomicU64,
    pub dns_dropped: AtomicU64,
    pub bytes_from_flow: AtomicU64,
    pub packets_from_lan: AtomicU64,
    pub packets_to_lan: AtomicU64,
    pub syns_seen: AtomicU64,
    pub direct_flows: AtomicU64,
    pub proxy_flows: AtomicU64,
    pub rejected_flows: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            connections_active: AtomicU64::new(0),
            connections_total: AtomicU64::new(0),
            bytes_from_lan: AtomicU64::new(0),
            bytes_to_lan: AtomicU64::new(0),
            dns_queries: AtomicU64::new(0),
            dns_dropped: AtomicU64::new(0),
            bytes_from_flow: AtomicU64::new(0),
            packets_from_lan: AtomicU64::new(0),
            packets_to_lan: AtomicU64::new(0),
            syns_seen: AtomicU64::new(0),
            direct_flows: AtomicU64::new(0),
            proxy_flows: AtomicU64::new(0),
            rejected_flows: AtomicU64::new(0),
        }
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            uptime_seconds: self.started.elapsed().as_secs(),
            connections_active: self.connections_active.load(Ordering::Relaxed),
            connections_total: self.connections_total.load(Ordering::Relaxed),
            bytes_from_lan: self.bytes_from_lan.load(Ordering::Relaxed),
            bytes_to_lan: self.bytes_to_lan.load(Ordering::Relaxed),
            dns_queries: self.dns_queries.load(Ordering::Relaxed),
            dns_dropped: self.dns_dropped.load(Ordering::Relaxed),
            bytes_from_flow: self.bytes_from_flow.load(Ordering::Relaxed),
            packets_from_lan: self.packets_from_lan.load(Ordering::Relaxed),
            packets_to_lan: self.packets_to_lan.load(Ordering::Relaxed),
            syns_seen: self.syns_seen.load(Ordering::Relaxed),
            direct_flows: self.direct_flows.load(Ordering::Relaxed),
            proxy_flows: self.proxy_flows.load(Ordering::Relaxed),
            rejected_flows: self.rejected_flows.load(Ordering::Relaxed),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Serialized view returned by `Status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub uptime_seconds: u64,
    pub connections_active: u64,
    pub connections_total: u64,
    pub bytes_from_lan: u64,
    pub bytes_to_lan: u64,
    pub dns_queries: u64,
    /// Absent from a core built before this counter existed; a rollback restores exactly
    /// that binary under the newer daemon, so the field must decode as zero.
    #[serde(default)]
    pub dns_dropped: u64,
    pub bytes_from_flow: u64,
    pub packets_from_lan: u64,
    pub packets_to_lan: u64,
    pub syns_seen: u64,
    #[serde(default)]
    pub direct_flows: u64,
    #[serde(default)]
    pub proxy_flows: u64,
    #[serde(default)]
    pub rejected_flows: u64,
}
