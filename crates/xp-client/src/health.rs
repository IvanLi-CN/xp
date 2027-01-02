//! Periodic per-group health probes replicating official Mihomo `HealthCheck` semantics.
//!
//! Each dynamic group (`url-test`, `fallback`, `load-balance`) runs its own interval (default
//! `300s`) and `lazy` gate (default `true`): an initial probe runs once at startup, subsequent
//! periodic probes run only if real traffic touched the group within its interval, and passive
//! `onDialFailed` triggers bypass the timer for that group.

use crate::client_log;
use crate::dispatch::{Dispatcher, RoutingSnapshot, direct_connect};
use crate::dns::Resolver;
use crate::policy_groups::{DIRECT_PROBE_ID, FAST_RECHECK_DELAY_MS, GroupProbeSpec, ProbeTarget};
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GroupScheduleKey {
    group_name: String,
    url: String,
    interval_secs: u64,
    timeout_ms: u64,
    lazy: bool,
    targets_signature: Vec<(String, String, String)>,
}

fn schedule_key(snapshot: &RoutingSnapshot, spec: &GroupProbeSpec) -> GroupScheduleKey {
    GroupScheduleKey {
        group_name: spec.group_name.clone(),
        url: spec.url.clone(),
        interval_secs: spec.interval_secs,
        timeout_ms: spec.timeout_ms,
        lazy: spec.lazy,
        targets_signature: snapshot
            .rules
            .groups
            .group_schedule_signature(&spec.group_name),
    }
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
    let current_keys: HashSet<GroupScheduleKey> = specs
        .iter()
        .map(|spec| schedule_key(snapshot, spec))
        .collect();
    next_due.retain(|key, _| current_keys.contains(key));

    let urgent = snapshot.rules.groups.health().take_urgent_groups();
    let mut batch = DueBatch::default();
    let mut merged: BTreeMap<(String, String), ProbeTarget> = BTreeMap::new();

    for spec in specs {
        let key = schedule_key(snapshot, &spec);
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

async fn wait_snapshot_changed(
    dispatcher: &Dispatcher,
    notify: &tokio::sync::Notify,
    current: &Arc<RoutingSnapshot>,
) {
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !Arc::ptr_eq(&dispatcher.snapshot(), current) {
            return;
        }
        notified.await;
    }
}

struct ProbeOutcome {
    ok: bool,
    latency_ms: u64,
    reason: Option<String>,
}

pub async fn run(dispatcher: Arc<Dispatcher>, resolver: Arc<Resolver>) {
    let probe_dispatcher = Arc::clone(&dispatcher);
    let probe_resolver = Arc::clone(&resolver);
    run_with_prober_detailed(
        dispatcher,
        resolver,
        Duration::from_millis(FAST_RECHECK_DELAY_MS),
        move |snapshot, target| {
            let dispatcher = Arc::clone(&probe_dispatcher);
            let resolver = Arc::clone(&probe_resolver);
            async move { execute_probe(&snapshot, &target, &dispatcher, &resolver).await }
        },
    )
    .await;
}

#[cfg(test)]
async fn run_with_prober<F, Fut>(
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    recheck_delay: Duration,
    probe_fn: F,
) where
    F: Fn(Arc<RoutingSnapshot>, ProbeTarget) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (bool, u64)> + Send + 'static,
{
    let probe_fn = Arc::new(probe_fn);
    run_with_prober_detailed(
        dispatcher,
        resolver,
        recheck_delay,
        move |snapshot, target| {
            let probe_fn = Arc::clone(&probe_fn);
            async move {
                let (ok, latency_ms) = probe_fn(snapshot, target).await;
                ProbeOutcome {
                    ok,
                    latency_ms,
                    reason: None,
                }
            }
        },
    )
    .await;
}

async fn run_with_prober_detailed<F, Fut>(
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    recheck_delay: Duration,
    probe_fn: F,
) where
    F: Fn(Arc<RoutingSnapshot>, ProbeTarget) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ProbeOutcome> + Send + 'static,
{
    let probe_fn = Arc::new(probe_fn);
    let notify = dispatcher.change_notify();
    let mut next_due: HashMap<GroupScheduleKey, Instant> = HashMap::new();
    let mut pending_rechecks = RecheckQueue::default();
    loop {
        let snapshot = dispatcher.snapshot();
        pending_rechecks.retain_valid(&snapshot);
        let health = snapshot.rules.groups.health();
        let urgent_notify = health.urgent_notify();
        let urgent_notified = urgent_notify.notified();
        tokio::pin!(urgent_notified);
        urgent_notified.as_mut().enable();

        let now = Instant::now();
        let mut batch = collect_due_batch(&snapshot, &mut next_due, now);
        pending_rechecks.merge_due(&mut batch.targets, now);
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
            let probe = probe_batch_with(
                snapshot.clone(),
                batch.targets.clone(),
                Arc::clone(&probe_fn),
            );
            tokio::pin!(probe);
            let cancelled = tokio::select! {
                rechecks = &mut probe => {
                    pending_rechecks.remove_targets(&batch.targets);
                    let completed = Instant::now();
                    let recheck_due = completed + recheck_delay;
                    for target in rechecks {
                        pending_rechecks.schedule(target, recheck_due);
                    }
                    false
                }
                _ = wait_snapshot_changed(&dispatcher, &notify, &snapshot) => true,
            };
            if cancelled {
                client_log::info(format!(
                    "health probe batch cancelled by snapshot reload (targets={})",
                    batch.targets.len()
                ));
                for name in &batch.urgent_groups {
                    snapshot.rules.groups.finish_urgent_group(name);
                }
                let dns_after = snapshot.dns_route();
                if dns_after != dns_before {
                    client_log::info(format!(
                        "dns route changed: {} -> {} (cleared dns cache and mapping)",
                        snapshot.format_dns_route(&dns_before),
                        snapshot.format_dns_route(&dns_after),
                    ));
                    resolver.clear();
                }
                continue;
            }
            let completed = Instant::now();
            for key in &batch.periodic_keys {
                next_due.insert(
                    key.clone(),
                    completed + Duration::from_secs(key.interval_secs),
                );
            }
            for name in &batch.urgent_groups {
                snapshot.rules.groups.finish_urgent_group(name);
            }
            log_group_transitions(&snapshot, &before);
            let dns_after = snapshot.dns_route();
            if dns_after != dns_before {
                client_log::info(format!(
                    "dns route changed: {} -> {} (cleared dns cache and mapping)",
                    snapshot.format_dns_route(&dns_before),
                    snapshot.format_dns_route(&dns_after),
                ));
                resolver.clear();
            }
        } else {
            for key in &batch.periodic_keys {
                next_due.insert(key.clone(), now + Duration::from_secs(key.interval_secs));
            }
            for name in &batch.urgent_groups {
                snapshot.rules.groups.finish_urgent_group(name);
            }
        }

        let next_periodic = next_due.values().min().copied();
        let next_recheck = pending_rechecks.next_due();
        let sleep_for = [next_periodic, next_recheck]
            .into_iter()
            .flatten()
            .min()
            .map(|due| due.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|| Duration::from_secs(snapshot.rules.groups.probe_interval_secs()));
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = wait_snapshot_changed(&dispatcher, &notify, &snapshot) => {}
            _ = &mut urgent_notified => {}
        }
    }
}

/// Fast confirmation rechecks waiting for their due time.
///
/// On reload, [`RecheckQueue::retain_valid`] drops targets that were removed or changed
/// fingerprint while preserving pending confirmation rechecks for unchanged groups.
#[derive(Default)]
struct RecheckQueue {
    entries: BTreeMap<(String, String), (Instant, ProbeTarget)>,
}

impl RecheckQueue {
    /// Queues one recheck; an existing entry keeps the earlier due time and longer timeout.
    fn schedule(&mut self, target: ProbeTarget, due: Instant) {
        let key = (target.endpoint_id.clone(), target.url.clone());
        self.entries
            .entry(key)
            .and_modify(|(existing_due, existing_target)| {
                *existing_due = (*existing_due).min(due);
                existing_target.timeout_ms = existing_target.timeout_ms.max(target.timeout_ms);
            })
            .or_insert((due, target));
    }

    /// Copies every due recheck into `targets`, merging with targets already in the batch.
    /// Entries stay queued until `remove_targets` runs after the batch completes.
    fn merge_due(&self, targets: &mut Vec<ProbeTarget>, now: Instant) {
        let due_targets: Vec<((String, String), ProbeTarget)> = self
            .entries
            .iter()
            .filter(|(_, (due, _))| *due <= now)
            .map(|(key, (_, target))| (key.clone(), target.clone()))
            .collect();
        if due_targets.is_empty() {
            return;
        }
        let mut merged: BTreeMap<(String, String), ProbeTarget> = targets
            .drain(..)
            .map(|target| ((target.endpoint_id.clone(), target.url.clone()), target))
            .collect();
        for (key, target) in due_targets {
            merged
                .entry(key)
                .and_modify(|existing| {
                    existing.timeout_ms = existing.timeout_ms.max(target.timeout_ms);
                    existing.interval_secs = existing.interval_secs.min(target.interval_secs);
                })
                .or_insert(target);
        }
        *targets = merged.into_values().collect();
    }

    fn next_due(&self) -> Option<Instant> {
        self.entries.values().map(|(due, _)| *due).min()
    }

    /// Drops scheduled rechecks for every target just probed so a resolved target does not
    /// fire a redundant fast recheck later.
    fn remove_targets(&mut self, targets: &[ProbeTarget]) {
        for target in targets {
            self.entries
                .remove(&(target.endpoint_id.clone(), target.url.clone()));
        }
    }

    /// Retains only rechecks whose `(endpoint_id, url, endpoint_fingerprint)` still matches
    /// a static reachable target in `snapshot`.
    fn retain_valid(&mut self, snapshot: &RoutingSnapshot) {
        if self.entries.is_empty() {
            return;
        }
        let valid = snapshot.rules.groups.static_probe_target_keys();
        self.entries.retain(|(endpoint_id, url), (_, target)| {
            valid.contains(&(
                endpoint_id.clone(),
                url.clone(),
                target.endpoint_fingerprint.clone(),
            ))
        });
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
    }
}

struct GroupTargetSnapshot {
    effective: ResolvedTarget,
    dry_run: ResolvedTarget,
    locked_member: Option<String>,
}

fn snapshot_group_targets(
    snapshot: &RoutingSnapshot,
    groups: &BTreeSet<String>,
) -> BTreeMap<String, GroupTargetSnapshot> {
    groups
        .iter()
        .map(|name| {
            let target = PolicyTarget::Group(name.clone());
            let effective = snapshot.rules.resolve_readonly(&target);
            let dry_run = snapshot.rules.resolve_dry_run_readonly(&target);
            let locked_member = snapshot
                .rules
                .groups
                .groups()
                .get(name)
                .and_then(|group| group.locked.as_ref())
                .map(|member| snapshot.format_group_member(member));
            (
                name.clone(),
                GroupTargetSnapshot {
                    effective,
                    dry_run,
                    locked_member,
                },
            )
        })
        .collect()
}

fn collect_group_transitions(
    snapshot: &RoutingSnapshot,
    before: &BTreeMap<String, GroupTargetSnapshot>,
) -> Vec<String> {
    let mut messages = Vec::new();
    for (name, old) in before {
        snapshot.rules.groups.advance_dry_run_url_test(name);
        let target = PolicyTarget::Group(name.clone());
        let new_effective = snapshot.rules.resolve_readonly(&target);
        let new_dry_run = snapshot.rules.resolve_dry_run_readonly(&target);
        if let Some(locked_label) = &old.locked_member {
            if new_dry_run != old.dry_run {
                let locked_note = if snapshot
                    .rules
                    .groups
                    .target_blocked_by_unavailable_lock(&target)
                {
                    "locked member unavailable, fail-closed on REJECT".to_owned()
                } else {
                    format!(
                        "real traffic kept on {}",
                        snapshot.format_target(&new_effective)
                    )
                };
                messages.push(format!(
                    "group '{name}' [locked -> {locked_label}] dry-run would switch: {} -> {} \
                     ({locked_note})",
                    snapshot.format_target(&old.dry_run),
                    snapshot.format_target(&new_dry_run),
                ));
            }
            if new_effective != old.effective {
                messages.push(format!(
                    "group '{name}' [locked -> {locked_label}] effective target updated via \
                     child: {} -> {}",
                    snapshot.format_target(&old.effective),
                    snapshot.format_target(&new_effective),
                ));
            }
        } else if new_effective != old.effective {
            messages.push(format!(
                "group '{name}' switched: {} -> {}",
                snapshot.format_target(&old.effective),
                snapshot.format_target(&new_effective),
            ));
        }
    }
    messages
}

fn log_group_transitions(
    snapshot: &RoutingSnapshot,
    before: &BTreeMap<String, GroupTargetSnapshot>,
) {
    for message in collect_group_transitions(snapshot, before) {
        client_log::info(message);
    }
}

fn probe_host_label(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| raw_url.to_owned())
}

async fn probe_batch_with<F, Fut>(
    snapshot: Arc<RoutingSnapshot>,
    targets: Vec<ProbeTarget>,
    probe_fn: Arc<F>,
) -> Vec<ProbeTarget>
where
    F: Fn(Arc<RoutingSnapshot>, ProbeTarget) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ProbeOutcome> + Send + 'static,
{
    let health = snapshot.rules.groups.health();
    let label_snap = Arc::clone(&snapshot);
    run_probe_batch_detailed(&health, Some(label_snap.as_ref()), targets, move |target| {
        let snap = Arc::clone(&snapshot);
        let probe_fn = Arc::clone(&probe_fn);
        async move { probe_fn(snap, target).await }
    })
    .await
}

#[cfg(test)]
async fn run_probe_batch<F, Fut>(
    health: &crate::policy_groups::HealthRegistry,
    targets: Vec<ProbeTarget>,
    probe_fn: F,
) -> Vec<ProbeTarget>
where
    F: Fn(ProbeTarget) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (bool, u64)> + Send + 'static,
{
    let probe_fn = Arc::new(probe_fn);
    run_probe_batch_detailed(health, None, targets, move |target| {
        let probe_fn = Arc::clone(&probe_fn);
        async move {
            let (ok, latency_ms) = probe_fn(target).await;
            ProbeOutcome {
                ok,
                latency_ms,
                reason: None,
            }
        }
    })
    .await
}

async fn run_probe_batch_detailed<F, Fut>(
    health: &crate::policy_groups::HealthRegistry,
    snapshot: Option<&RoutingSnapshot>,
    targets: Vec<ProbeTarget>,
    probe_fn: F,
) -> Vec<ProbeTarget>
where
    F: Fn(ProbeTarget) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ProbeOutcome> + Send + 'static,
{
    let probe_fn = Arc::new(probe_fn);
    let mut iter = targets.into_iter();
    let mut tasks = JoinSet::new();
    let mut rechecks = Vec::new();
    let spawn_next = |tasks: &mut JoinSet<_>, target: ProbeTarget| {
        let probe_fn = Arc::clone(&probe_fn);
        tasks.spawn(async move {
            let outcome = probe_fn(target.clone()).await;
            (target, outcome)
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
            Ok((target, outcome)) => {
                let record = health.record_probe_outcome(
                    &target.endpoint_id,
                    &target.url,
                    outcome.ok,
                    outcome.latency_ms,
                );
                let label = snapshot
                    .map(|s| s.endpoint_label(&target.endpoint_id))
                    .unwrap_or_else(|| target.endpoint_id.clone());
                let host = probe_host_label(&target.url);
                let reason = outcome.reason.as_deref().unwrap_or("probe failed");
                if outcome.ok {
                    if !record.prev_healthy || record.prev_failures > 0 {
                        client_log::info(format!(
                            "probe recovered endpoint={label} url={host} latency={}ms \
                             (prev_healthy={} prev_failures={})",
                            outcome.latency_ms, record.prev_healthy, record.prev_failures,
                        ));
                    }
                } else if record.needs_recheck {
                    client_log::warn(format!(
                        "probe failed endpoint={label} url={host} latency={}ms \
                         failures={}/3 reason={reason} (debouncing, scheduling fast recheck)",
                        outcome.latency_ms, record.now_failures,
                    ));
                    rechecks.push(target);
                } else if record.prev_healthy && !record.now_healthy {
                    client_log::warn(format!(
                        "probe failed endpoint={label} url={host} latency={}ms \
                         failures={}/3 reason={reason} (marked unhealthy)",
                        outcome.latency_ms, record.now_failures,
                    ));
                } else if !record.now_healthy {
                    client_log::warn_throttled(
                        &format!("probe_down:{}", target.endpoint_id),
                        Duration::from_secs(300),
                        format!(
                            "probe still failing endpoint={label} url={host} latency={}ms \
                             failures={} reason={reason}",
                            outcome.latency_ms, record.now_failures,
                        ),
                    );
                }
            }
            Err(error) => {
                if !error.is_cancelled() {
                    client_log::warn(format!("health probe task failed: {error}"));
                }
            }
        }
    }
    rechecks
}

async fn execute_probe(
    snapshot: &RoutingSnapshot,
    target: &ProbeTarget,
    dispatcher: &Arc<Dispatcher>,
    resolver: &Arc<Resolver>,
) -> ProbeOutcome {
    let direct = target.endpoint_id == DIRECT_PROBE_ID;
    let pool = if direct {
        None
    } else {
        snapshot.pools.get(&target.endpoint_id).cloned()
    };
    if !direct && pool.is_none() {
        return ProbeOutcome {
            ok: false,
            latency_ms: 0,
            reason: Some("missing transport pool".to_owned()),
        };
    }
    let started = Instant::now();
    let probe = async {
        let Some((host, port)) = parse_probe_target(&target.url) else {
            return Err("invalid probe url".to_owned());
        };
        if let Some(pool) = &pool {
            return probe_pool_url(pool, &target.url, &host, port).await;
        }
        let Some(addresses) =
            resolve_direct_probe(&host, port, snapshot, dispatcher, resolver).await
        else {
            return Err("direct dns resolve failed".to_owned());
        };
        let mut tasks = JoinSet::new();
        for address in addresses {
            let protector = snapshot.protector.clone();
            let dns_upstream = snapshot.direct_dns_upstream;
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
        if reachable {
            Ok(())
        } else {
            Err("direct probe failed".to_owned())
        }
    };
    let outcome = tokio::time::timeout(Duration::from_millis(target.timeout_ms), probe).await;
    let latency = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    match outcome {
        Ok(Ok(())) => ProbeOutcome {
            ok: true,
            latency_ms: latency,
            reason: None,
        },
        Ok(Err(reason)) => ProbeOutcome {
            ok: false,
            latency_ms: latency,
            reason: Some(reason),
        },
        Err(_) => ProbeOutcome {
            ok: false,
            latency_ms: latency,
            reason: Some(format!("timeout ({}ms)", target.timeout_ms)),
        },
    }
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
    probe_http_flow_detailed(flow, raw_url, host).await.is_ok()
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

async fn probe_pool_url(pool: &Pool, raw_url: &str, host: &str, port: u16) -> Result<(), String> {
    let flow = pool
        .connect(&Target::new(host.to_owned(), port))
        .await
        .map_err(|err| format!("connect: {err}"))?;
    probe_http_flow_detailed(flow, raw_url, host).await
}

#[cfg(test)]
async fn probe_http_flow(flow: Flow, raw_url: &str, host: &str) -> bool {
    probe_http_flow_detailed(flow, raw_url, host).await.is_ok()
}

async fn probe_http_flow_detailed(mut flow: Flow, raw_url: &str, host: &str) -> Result<(), String> {
    let Ok(url) = Url::parse(raw_url) else {
        let _ = flow.shutdown().await;
        return Err("invalid probe url".to_owned());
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
        let Some(connector) = probe_tls_connector() else {
            let _ = flow.shutdown().await;
            return Err("tls init failed".to_owned());
        };
        let clean_host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let Ok(server_name) = rustls::pki_types::ServerName::try_from(clean_host.to_owned()) else {
            let _ = flow.shutdown().await;
            return Err("invalid tls server name".to_owned());
        };
        let mut tls = connector
            .connect(server_name, flow)
            .await
            .map_err(|err| format!("tls: {err}"))?;
        if tls.write_all(req.as_bytes()).await.is_err() || tls.flush().await.is_err() {
            let _ = tls.shutdown().await;
            return Err("http write failed".to_owned());
        }
        return if read_http_status_line(&mut tls).await {
            Ok(())
        } else {
            Err("http status invalid/eof".to_owned())
        };
    }
    if flow.write_all(req.as_bytes()).await.is_err() {
        let _ = flow.shutdown().await;
        return Err("http write failed".to_owned());
    }
    let _ = flow.shutdown().await;
    if read_http_status_line(&mut flow).await {
        Ok(())
    } else {
        Err("http status invalid/eof".to_owned())
    }
}

async fn read_http_status_line<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> bool {
    let mut buf = [0u8; 512];
    let mut len = 0usize;
    while len < buf.len() {
        let n = match stream.read(&mut buf[len..]).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        len += n;
        if buf[..len].contains(&b'\n') {
            break;
        }
    }
    is_valid_http_status_line(&buf[..len])
}

fn is_valid_http_status_line(bytes: &[u8]) -> bool {
    let line = bytes
        .split(|b| *b == b'\n')
        .next()
        .unwrap_or(bytes)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| bytes.split(|b| *b == b'\n').next().unwrap_or(bytes));
    if !line.starts_with(b"HTTP/") {
        return false;
    }
    let Some(space_idx) = line.iter().position(|b| *b == b' ') else {
        return false;
    };
    let rest = &line[space_idx + 1..];
    if rest.len() < 3 || !rest[..3].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&rest[..3]) else {
        return false;
    };
    text.parse::<u16>()
        .is_ok_and(|code| (100..=599).contains(&code))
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
    dispatcher: &Arc<Dispatcher>,
    resolver: &Arc<Resolver>,
) -> Option<Vec<SocketAddr>> {
    let addresses = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        let resolved = resolver.resolve_direct_hosts(host, dispatcher).await;
        if !resolved.is_empty() {
            resolved
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect()
        } else if snapshot.protector.is_some() {
            crate::dns::resolve_host_protected(
                host,
                snapshot.direct_dns_upstream,
                snapshot.protector.as_deref(),
            )
            .await
            .ok()?
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect()
        } else {
            resolve(host, port).await
        }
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

#[cfg(test)]
#[path = "health_scheduler_tests.rs"]
mod scheduler_tests;

#[cfg(test)]
#[path = "health_lock_tests.rs"]
mod lock_tests;
