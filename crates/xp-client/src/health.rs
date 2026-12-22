//! Periodic member health probes for `url-test`, `fallback` and `load-balance` groups.
//!
//! A probe dials the group's test URL host through each endpoint and records reachability and
//! connect latency. Group resolution reads the registry on every flow, so a failed member is
//! skipped without rebuilding the routing snapshot. HTTPS test URLs are probed at the TCP layer:
//! a completed tunnel handshake to the target port is enough to separate a dead endpoint from a
//! live one without linking a TLS client into the core.

use crate::dispatch::{Dispatcher, RoutingSnapshot};
use crate::policy_groups::{HealthRegistry, ProbeTarget};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::lookup_host;
use tokio::task::JoinSet;
use url::Url;
use xp_transport::Target;

const PROBE_BATCH: usize = 8;

pub async fn run(dispatcher: Arc<Dispatcher>) {
    let notify = dispatcher.change_notify();
    loop {
        let snapshot = dispatcher.snapshot();
        let interval = snapshot.rules.groups.probe_interval_secs();
        let notified = notify.notified();
        probe_snapshot(snapshot).await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            _ = notified => {}
        }
    }
}

async fn probe_snapshot(snapshot: Arc<RoutingSnapshot>) {
    let targets = snapshot.rules.groups.probe_targets();
    if targets.is_empty() {
        return;
    }
    let health = snapshot.rules.groups.health();
    for batch in targets.chunks(PROBE_BATCH) {
        let mut tasks = JoinSet::new();
        for target in batch {
            let snapshot = snapshot.clone();
            let health = health.clone();
            let target = target.clone();
            tasks.spawn(async move {
                probe_one(&snapshot, &target, &health).await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                eprintln!("xp-client: health probe task failed: {error}");
            }
        }
    }
}

async fn probe_one(snapshot: &RoutingSnapshot, target: &ProbeTarget, health: &HealthRegistry) {
    let Some(pool) = snapshot.pools.get(&target.endpoint_id) else {
        health.record(&target.endpoint_id, &target.url, false, 0);
        return;
    };
    let started = Instant::now();
    let probe = async {
        let Ok(url) = Url::parse(&target.url) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        let port = url.port_or_known_default().unwrap_or(443);
        let Some(address) = resolve(host, port).await else {
            return false;
        };
        pool.connect(&Target::new(address.ip().to_string(), port))
            .await
            .is_ok()
    };
    let outcome = tokio::time::timeout(Duration::from_millis(target.timeout_ms), probe).await;
    let latency = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    health.record(
        &target.endpoint_id,
        &target.url,
        matches!(outcome, Ok(true)),
        latency,
    );
}

async fn resolve(host: &str, port: u16) -> Option<std::net::SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(std::net::SocketAddr::new(ip, port));
    }
    lookup_host((host, port)).await.ok()?.next()
}
