//! Periodic per-group health probes replicating official Mihomo `HealthCheck` semantics.
//!
//! Each dynamic group (`url-test`, `fallback`, `load-balance`) runs its own interval (default
//! `300s`) and `lazy` gate (default `true`): an initial probe runs once at startup, subsequent
//! periodic probes run only if real traffic touched the group within its interval, and passive
//! `onDialFailed` triggers bypass the timer for that group.

use crate::client_log;
use crate::dispatch::{Dispatcher, RoutingSnapshot, direct_connect};
use crate::dns::Resolver;
use crate::policy_groups::{DIRECT_PROBE_ID, GroupProbeSpec, ProbeTarget};
use crate::routing::{PolicyTarget, ResolvedTarget};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::lookup_host;
use tokio::task::JoinSet;
use url::Url;
use xp_transport::{Flow, Pool, Target};

/// Matches Mihomo `adapter/provider/healthcheck.go` `b.SetLimit(10)`.
const PROBE_CONCURRENCY: usize = 10;

type GroupScheduleKey = (String, String, u64);

fn schedule_key(spec: &GroupProbeSpec) -> GroupScheduleKey {
    (
        spec.group_name.clone(),
        spec.url.clone(),
        spec.interval_secs,
    )
}

#[derive(Debug, Default)]
struct DueBatch {
    periodic_keys: Vec<GroupScheduleKey>,
    urgent_groups: Vec<String>,
    active_groups: BTreeSet<String>,
    targets: Vec<ProbeTarget>,
}

/// Computes which direct-member probes are due on this tick and advances skipped lazy timers.
fn collect_due_batch(
    snapshot: &RoutingSnapshot,
    next_due: &mut HashMap<GroupScheduleKey, Instant>,
    now: Instant,
) -> DueBatch {
    let specs = snapshot.rules.groups.group_probe_specs();
    let current_keys: HashSet<GroupScheduleKey> = specs.iter().map(schedule_key).collect();
    next_due.retain(|key, _| current_keys.contains(key));

    let urgent = snapshot.rules.groups.health().take_urgent_groups();
    let mut batch = DueBatch::default();
    let mut merged: BTreeMap<(String, String), ProbeTarget> = BTreeMap::new();

    for spec in specs {
        let key = schedule_key(&spec);
        let is_urgent = urgent.contains(&spec.group_name);
        let is_initial = !next_due.contains_key(&key);
        let is_periodic_due = next_due.get(&key).is_some_and(|due| *due <= now);

        let should_probe = if is_urgent || is_initial {
            true
        } else if is_periodic_due {
            if snapshot
                .rules
                .groups
                .should_run_periodic_probe(&spec.group_name, now)
            {
                true
            } else {
                next_due.insert(key, now + Duration::from_secs(spec.interval_secs));
                continue;
            }
        } else {
            false
        };

        if !should_probe {
            continue;
        }
        if is_initial || is_periodic_due {
            batch.periodic_keys.push(key);
        }
        if is_urgent {
            batch.urgent_groups.push(spec.group_name.clone());
        }
        batch.active_groups.insert(spec.group_name.clone());
        for target in snapshot
            .rules
            .groups
            .direct_probe_targets_for_group(&spec.group_name)
        {
            merged
                .entry((target.endpoint_id.clone(), target.url.clone()))
                .and_modify(|existing| {
                    existing.timeout_ms = existing.timeout_ms.max(target.timeout_ms);
                    existing.interval_secs = existing.interval_secs.min(target.interval_secs);
                })
                .or_insert(target);
        }
    }

    for group_name in urgent {
        if !batch.urgent_groups.contains(&group_name) {
            snapshot.rules.groups.finish_urgent_group(&group_name);
        }
    }
    batch.targets = merged.into_values().collect();
    batch
}

pub async fn run(dispatcher: Arc<Dispatcher>, resolver: Arc<Resolver>) {
    let notify = dispatcher.change_notify();
    let mut next_due: HashMap<GroupScheduleKey, Instant> = HashMap::new();
    loop {
        let snapshot = dispatcher.snapshot();
        let health = snapshot.rules.groups.health();
        let urgent_notify = health.urgent_notify();
        let notified = notify.notified();
        let urgent_notified = urgent_notify.notified();
        tokio::pin!(notified, urgent_notified);
        notified.as_mut().enable();
        urgent_notified.as_mut().enable();

        let now = Instant::now();
        let batch = collect_due_batch(&snapshot, &mut next_due, now);
        if !batch.targets.is_empty() {
            let dns_before = snapshot.dns_route();
            let all_dynamic_groups: BTreeSet<String> = snapshot
                .rules
                .groups
                .group_probe_specs()
                .into_iter()
                .map(|s| s.group_name)
                .collect();
            let before = snapshot_group_targets(&snapshot, &all_dynamic_groups);
            let probe = probe_batch(snapshot.clone(), batch.targets.clone());
            tokio::pin!(probe);
            let cancelled = tokio::select! {
                _ = &mut probe => false,
                _ = &mut notified => true,
            };
            if cancelled {
                for name in &batch.urgent_groups {
                    snapshot.rules.groups.finish_urgent_group(name);
                }
                if snapshot.dns_route() != dns_before {
                    resolver.clear_cache();
                }
                continue;
            }
            let completed = Instant::now();
            for key in &batch.periodic_keys {
                next_due.insert(key.clone(), completed + Duration::from_secs(key.2));
            }
            for name in &batch.urgent_groups {
                snapshot.rules.groups.finish_urgent_group(name);
            }
            log_group_transitions(&snapshot, &before);
            if snapshot.dns_route() != dns_before {
                resolver.clear_cache();
            }
        } else {
            for key in &batch.periodic_keys {
                next_due.insert(key.clone(), now + Duration::from_secs(key.2));
            }
            for name in &batch.urgent_groups {
                snapshot.rules.groups.finish_urgent_group(name);
            }
        }

        let sleep_for = next_due
            .values()
            .min()
            .map(|due| due.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|| Duration::from_secs(snapshot.rules.groups.probe_interval_secs()));
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = &mut notified => {}
            _ = &mut urgent_notified => {}
        }
    }
}

fn snapshot_group_targets(
    snapshot: &RoutingSnapshot,
    groups: &BTreeSet<String>,
) -> BTreeMap<String, ResolvedTarget> {
    groups
        .iter()
        .map(|name| {
            let target = snapshot
                .rules
                .resolve_readonly(&PolicyTarget::Group(name.clone()));
            (name.clone(), target)
        })
        .collect()
}

fn log_group_transitions(snapshot: &RoutingSnapshot, before: &BTreeMap<String, ResolvedTarget>) {
    for (name, old) in before {
        let new = snapshot
            .rules
            .resolve_readonly(&PolicyTarget::Group(name.clone()));
        if &new != old {
            client_log::info(format!("group '{name}' switched: {old:?} -> {new:?}"));
        }
    }
}

async fn probe_batch(snapshot: Arc<RoutingSnapshot>, targets: Vec<ProbeTarget>) {
    let health = snapshot.rules.groups.health();
    run_probe_batch(&health, targets, move |target| {
        let snap = Arc::clone(&snapshot);
        async move { execute_probe(&snap, &target).await }
    })
    .await;
}

async fn run_probe_batch<F, Fut>(
    health: &crate::policy_groups::HealthRegistry,
    targets: Vec<ProbeTarget>,
    probe_fn: F,
) where
    F: Fn(ProbeTarget) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (bool, u64)> + Send + 'static,
{
    let probe_fn = Arc::new(probe_fn);
    let mut iter = targets.into_iter();
    let mut tasks = JoinSet::new();
    let spawn_next = |tasks: &mut JoinSet<_>, target: ProbeTarget| {
        let probe_fn = Arc::clone(&probe_fn);
        tasks.spawn(async move {
            let (healthy, latency) = probe_fn(target.clone()).await;
            (target.endpoint_id, target.url, healthy, latency)
        });
    };
    for _ in 0..PROBE_CONCURRENCY {
        let Some(target) = iter.next() else { break };
        spawn_next(&mut tasks, target);
    }
    while let Some(result) = tasks.join_next().await {
        if let Some(next_target) = iter.next() {
            spawn_next(&mut tasks, next_target);
        }
        match result {
            Ok((endpoint_id, url, healthy, latency)) => {
                health.record(&endpoint_id, &url, healthy, latency);
            }
            Err(error) => {
                if !error.is_cancelled() {
                    client_log::warn(format!("health probe task failed: {error}"));
                }
            }
        }
    }
}

async fn execute_probe(snapshot: &RoutingSnapshot, target: &ProbeTarget) -> (bool, u64) {
    let direct = target.endpoint_id == DIRECT_PROBE_ID;
    let pool = if direct {
        None
    } else {
        snapshot.pools.get(&target.endpoint_id).cloned()
    };
    if !direct && pool.is_none() {
        return (false, 0);
    }
    let started = Instant::now();
    let probe = async {
        let Some((host, port)) = parse_probe_target(&target.url) else {
            return false;
        };
        if let Some(pool) = &pool {
            return probe_pool_url(pool, &target.url, &host, port).await;
        }
        let Some(addresses) = resolve_direct_probe(&host, port, snapshot).await else {
            return false;
        };
        let mut tasks = JoinSet::new();
        for address in addresses {
            let protector = snapshot.protector.clone();
            let dns_upstream = snapshot.dns_upstream;
            let raw_url = target.url.clone();
            let tls_host = host.clone();
            tasks.spawn(async move {
                probe_direct_address(
                    address,
                    &raw_url,
                    &tls_host,
                    protector.as_deref(),
                    dns_upstream,
                )
                .await
            });
        }
        let mut reachable = false;
        while let Some(result) = tasks.join_next().await {
            if matches!(result, Ok(true)) {
                reachable = true;
                tasks.abort_all();
                break;
            }
        }
        reachable
    };
    let outcome = tokio::time::timeout(Duration::from_millis(target.timeout_ms), probe).await;
    let latency = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    (matches!(outcome, Ok(true)), latency)
}

pub(crate) async fn probe_direct_address(
    address: SocketAddr,
    raw_url: &str,
    host: &str,
    protector: Option<&dyn xp_transport::SocketProtector>,
    dns_upstream: SocketAddr,
) -> bool {
    let target = Target::new(address.ip().to_string(), address.port());
    let Ok(flow) = direct_connect(&target, protector, dns_upstream).await else {
        return false;
    };
    probe_http_flow(flow, raw_url, host).await
}

fn probe_tls_connector() -> Option<tokio_rustls::TlsConnector> {
    static CONNECTOR: OnceLock<Option<tokio_rustls::TlsConnector>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .ok()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Some(tokio_rustls::TlsConnector::from(Arc::new(config)))
        })
        .clone()
}

async fn probe_pool_url(pool: &Pool, raw_url: &str, host: &str, port: u16) -> bool {
    let Ok(flow) = pool.connect(&Target::new(host.to_owned(), port)).await else {
        return false;
    };
    probe_http_flow(flow, raw_url, host).await
}

async fn probe_http_flow(mut flow: Flow, raw_url: &str, host: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        let _ = flow.shutdown().await;
        return false;
    };
    let path = match url.query() {
        Some(q) if !q.is_empty() => format!("{}?{q}", url.path()),
        _ if url.path().is_empty() => "/".to_owned(),
        _ => url.path().to_owned(),
    };
    let req = format!(
        "HEAD {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: xp-client\r\n\
         Connection: close\r\n\r\n"
    );
    if url.scheme() == "https" {
        if host.parse::<IpAddr>().is_ok() {
            let _ = flow.shutdown().await;
            let mut byte = [0u8; 1];
            return flow.read(&mut byte).await.is_ok();
        }
        let Some(connector) = probe_tls_connector() else {
            let _ = flow.shutdown().await;
            return false;
        };
        let Ok(server_name) = rustls::pki_types::ServerName::try_from(host.to_owned()) else {
            let _ = flow.shutdown().await;
            return false;
        };
        let Ok(mut tls) = connector.connect(server_name, flow).await else {
            return false;
        };
        if tls.write_all(req.as_bytes()).await.is_err() || tls.flush().await.is_err() {
            let _ = tls.shutdown().await;
            return false;
        }
        let ok = read_http_head_and_drain(&mut tls).await;
        let _ = tls.shutdown().await;
        return ok;
    }
    if flow.write_all(req.as_bytes()).await.is_err() {
        let _ = flow.shutdown().await;
        return false;
    }
    let _ = flow.shutdown().await;
    read_http_head_and_drain(&mut flow).await
}

async fn read_http_head_and_drain<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> bool {
    let mut head = [0u8; 64];
    let n = match stream.read(&mut head).await {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    let ok = head[..n].starts_with(b"HTTP/");
    let mut drained = n;
    let mut scratch = [0u8; 512];
    while drained < 4096 {
        match stream.read(&mut scratch).await {
            Ok(0) | Err(_) => break,
            Ok(read) => drained += read,
        }
    }
    ok
}

#[cfg(test)]
pub(crate) fn probe_url_is_allowed(raw: &str) -> bool {
    parse_probe_target(raw).is_some()
}

fn parse_probe_target(raw: &str) -> Option<(String, u16)> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url
        .host_str()?
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or_else(|| url.host_str().unwrap_or_default());
    if host.is_empty() {
        return None;
    }
    if let Ok(ip) = host.parse::<IpAddr>()
        && crate::fetch::is_internal_ip(ip)
    {
        return None;
    }
    let port = url.port_or_known_default().unwrap_or(443);
    Some((host.to_owned(), port))
}

async fn resolve_direct_probe(
    host: &str,
    port: u16,
    snapshot: &RoutingSnapshot,
) -> Option<Vec<SocketAddr>> {
    let addresses = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else if snapshot.protector.is_some() {
        crate::dns::resolve_host_protected(
            host,
            snapshot.dns_upstream,
            snapshot.protector.as_deref(),
        )
        .await
        .ok()?
        .into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect()
    } else {
        resolve(host, port).await
    };
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| crate::fetch::is_internal_ip(address.ip()))
    {
        return None;
    }
    Some(addresses)
}

#[cfg(test)]
async fn probe_addresses(raw: &str) -> Option<Vec<SocketAddr>> {
    let (host, port) = parse_probe_target(raw)?;
    let addresses = resolve(&host, port).await;
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| crate::fetch::is_internal_ip(address.ip()))
    {
        return None;
    }
    Some(addresses)
}

async fn resolve(host: &str, port: u16) -> Vec<SocketAddr> {
    let host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, port)];
    }
    lookup_host((host, port))
        .await
        .map(|addresses| addresses.collect())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
