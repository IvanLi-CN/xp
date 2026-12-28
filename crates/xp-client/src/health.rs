//! Periodic member health probes for `url-test`, `fallback` and `load-balance` groups.
//!
//! A probe dials the group's test URL host through each endpoint and records reachability and
//! connect latency. Group resolution reads the registry on every flow, so a failed member is
//! skipped without rebuilding the routing snapshot. HTTPS test URLs are probed at the TCP layer:
//! a completed tunnel handshake to the target port is enough to separate a dead endpoint from a
//! live one without linking a TLS client into the core.

use crate::dispatch::{Dispatcher, RoutingSnapshot, direct_connect};
use crate::dns::Resolver;
use crate::policy_groups::{DIRECT_PROBE_ID, HealthRegistry, ProbeTarget};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::lookup_host;
use tokio::task::JoinSet;
use url::Url;
use xp_transport::{Flow, Pool, Target};

const PROBE_CONCURRENCY: usize = 16;

type ProbeKey = (String, String, String, u64, u64);

fn probe_key(target: &ProbeTarget) -> ProbeKey {
    (
        target.endpoint_id.clone(),
        target.endpoint_fingerprint.clone(),
        target.url.clone(),
        target.interval_secs,
        target.timeout_ms,
    )
}

pub async fn run(dispatcher: Arc<Dispatcher>, resolver: Arc<Resolver>) {
    let notify = dispatcher.change_notify();
    let mut next_due: HashMap<ProbeKey, Instant> = HashMap::new();
    loop {
        let snapshot = dispatcher.snapshot();
        let targets: Vec<ProbeTarget> = snapshot
            .rules
            .groups
            .probe_targets()
            .into_iter()
            .filter(|target| {
                target.endpoint_id == DIRECT_PROBE_ID
                    || snapshot.pools.contains_key(&target.endpoint_id)
            })
            .collect();
        let current_keys: HashSet<ProbeKey> = targets.iter().map(probe_key).collect();
        next_due.retain(|key, _| current_keys.contains(key));
        let now = Instant::now();
        let due: Vec<ProbeTarget> = targets
            .iter()
            .filter(|target| {
                next_due
                    .get(&probe_key(target))
                    .is_none_or(|due| *due <= now)
            })
            .cloned()
            .collect();
        let dns_before = snapshot.dns_route();
        let notified = notify.notified();
        tokio::pin!(notified);
        let probe = probe_snapshot(snapshot.clone(), resolver.clone(), due.clone());
        tokio::pin!(probe);
        let cancelled = tokio::select! {
            _ = &mut probe => false,
            _ = &mut notified => true,
        };
        if cancelled {
            for target in &due {
                next_due.remove(&probe_key(target));
            }
            if snapshot.dns_route() != dns_before {
                resolver.clear();
            }
            continue;
        }
        // A probe that outlives its interval must not become immediately due again; schedule
        // the next round from completion, not from the start.
        let completed = Instant::now();
        for target in &due {
            next_due.insert(
                probe_key(target),
                completed + Duration::from_secs(target.interval_secs),
            );
        }
        if snapshot.dns_route() != dns_before {
            resolver.clear();
        }
        let sleep_for = targets
            .iter()
            .filter_map(|target| next_due.get(&probe_key(target)))
            .min()
            .map(|due| due.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|| Duration::from_secs(snapshot.rules.groups.probe_interval_secs()));
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = &mut notified => {}
        }
    }
}

async fn probe_snapshot(
    snapshot: Arc<RoutingSnapshot>,
    resolver: Arc<Resolver>,
    targets: Vec<ProbeTarget>,
) {
    if targets.is_empty() {
        return;
    }
    let health = snapshot.rules.groups.health();
    let priority_ids = snapshot.rules.groups.active_selected_endpoints();
    let mut observed_dns = snapshot.dns_route();
    let snap = Arc::clone(&snapshot);
    run_probe_schedule(
        &health,
        targets,
        &priority_ids,
        move |target, retry_on_first_fail| {
            let snap = Arc::clone(&snap);
            async move { probe_target_with_retry(&snap, &target, retry_on_first_fail).await }
        },
        || {
            let current_dns = snapshot.dns_route();
            if current_dns != observed_dns {
                resolver.clear();
                observed_dns = current_dns;
            }
        },
    )
    .await;
}

async fn run_probe_schedule<F, Fut>(
    health: &HealthRegistry,
    targets: Vec<ProbeTarget>,
    priority_ids: &BTreeSet<String>,
    probe_fn: F,
    mut on_published: impl FnMut(),
) where
    F: Fn(ProbeTarget, bool) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (bool, u64)> + Send + 'static,
{
    let probe_fn = Arc::new(probe_fn);
    let mut pending_priority = targets
        .iter()
        .filter(|t| {
            priority_ids.contains(&t.endpoint_id)
                && health.endpoint(&t.endpoint_id, Some(&t.url)).is_none()
        })
        .count();
    let mut deferred: Vec<(String, String, bool, u64)> = Vec::new();
    let mut iter = targets.into_iter();
    let mut tasks = JoinSet::new();

    let spawn_next = |tasks: &mut JoinSet<_>, target: ProbeTarget| {
        let is_priority_cold = priority_ids.contains(&target.endpoint_id)
            && health
                .endpoint(&target.endpoint_id, Some(&target.url))
                .is_none();
        let retry_on_first_fail = target.endpoint_id != DIRECT_PROBE_ID
            && health
                .endpoint(&target.endpoint_id, Some(&target.url))
                .is_none_or(|h| h.healthy);
        let probe_fn = Arc::clone(&probe_fn);
        tasks.spawn(async move {
            let (healthy, latency) = probe_fn(target.clone(), retry_on_first_fail).await;
            (
                target.endpoint_id,
                target.url,
                is_priority_cold,
                healthy,
                latency,
            )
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
        let (endpoint_id, url, is_priority_cold, healthy, latency) = match result {
            Ok(item) => item,
            Err(error) => {
                if !error.is_cancelled() {
                    eprintln!("xp-client: health probe task failed: {error}");
                }
                continue;
            }
        };
        if is_priority_cold || pending_priority == 0 {
            health.record(&endpoint_id, &url, healthy, latency);
            if is_priority_cold && pending_priority > 0 {
                pending_priority -= 1;
            }
            if pending_priority == 0 && !deferred.is_empty() {
                for (id, durl, dhealthy, dlatency) in deferred.drain(..) {
                    health.record(&id, &durl, dhealthy, dlatency);
                }
            }
            on_published();
        } else {
            deferred.push((endpoint_id, url, healthy, latency));
        }
    }
    if !deferred.is_empty() {
        for (id, durl, dhealthy, dlatency) in deferred.drain(..) {
            health.record(&id, &durl, dhealthy, dlatency);
        }
        on_published();
    }
}

async fn run_with_retry<F, Fut>(retry_on_first_fail: bool, mut attempt: F) -> (bool, u64)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = (bool, u64)>,
{
    let first = attempt().await;
    if first.0 || !retry_on_first_fail {
        return first;
    }
    attempt().await
}

async fn probe_target_with_retry(
    snapshot: &RoutingSnapshot,
    target: &ProbeTarget,
    retry_on_first_fail: bool,
) -> (bool, u64) {
    let direct = target.endpoint_id == DIRECT_PROBE_ID;
    let has_pool = !direct && snapshot.pools.contains_key(&target.endpoint_id);
    if !direct && !has_pool {
        return (false, 0);
    }
    run_with_retry(retry_on_first_fail && has_pool, || {
        execute_probe(snapshot, target)
    })
    .await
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
            // Pass the hostname through the candidate tunnel and complete a real HTTP HEAD
            // exchange with clean shutdown: dropping an unread XHTTP H2 stream emits
            // RST_STREAM(CANCEL) while pending_accept on the server, triggering
            // GOAWAY(ENHANCE_YOUR_CALM, too_many_resets).
            return probe_pool_url(pool, &target.url, &host, port).await;
        }
        let Some(addresses) = resolve_direct_probe(&host, port, snapshot).await else {
            return false;
        };
        let mut tasks = JoinSet::new();
        for address in addresses {
            let protector = snapshot.protector.clone();
            let dns_upstream = snapshot.dns_upstream;
            let host = address.ip().to_string();
            let port = address.port();
            tasks.spawn(async move {
                direct_connect(&Target::new(host, port), protector.as_deref(), dns_upstream)
                    .await
                    .is_ok()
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
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolve_accepts_bracketed_ipv6_literals() {
        let addresses = resolve("[::1]", 53).await;
        assert_eq!(
            addresses,
            vec![SocketAddr::new(
                IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                53
            )]
        );
    }

    #[tokio::test]
    async fn probe_addresses_reject_internal_and_non_http_targets() {
        assert!(probe_addresses("http://127.0.0.1:9/").await.is_none());
        assert!(probe_addresses("http://[::1]:9/").await.is_none());
        assert!(probe_addresses("http://10.0.0.1:80/").await.is_none());
        assert!(probe_addresses("file:///etc/passwd").await.is_none());
        assert!(probe_addresses("http://93.184.216.34:80/").await.is_some());
    }

    #[tokio::test]
    async fn probe_http_flow_sends_head_and_shuts_down_before_returning() {
        let (client, mut server) = tokio::io::duplex(4096);
        let server_task = tokio::spawn(async move {
            let mut req = Vec::new();
            server.read_to_end(&mut req).await.expect("client EOF");
            assert!(
                req.starts_with(b"HEAD /generate_204 HTTP/1.1\r\n"),
                "unexpected request: {}",
                String::from_utf8_lossy(&req)
            );
            server
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .await
                .expect("write response");
            server.shutdown().await.expect("server EOF");
        });
        let ok = probe_http_flow(
            Box::new(client),
            "http://www.gstatic.com/generate_204",
            "www.gstatic.com",
        )
        .await;
        server_task.await.expect("server task");
        assert!(ok);
    }

    #[tokio::test]
    async fn cold_or_healthy_probe_retries_once_before_marking_unhealthy() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = AtomicUsize::new(0);
        let (ok, latency) = run_with_retry(true, || {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            async move { if n == 0 { (false, 5000) } else { (true, 420) } }
        })
        .await;
        assert!(ok);
        assert_eq!(latency, 420);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let attempts2 = AtomicUsize::new(0);
        let (ok2, _) = run_with_retry(true, || {
            attempts2.fetch_add(1, Ordering::SeqCst);
            async { (false, 5000) }
        })
        .await;
        assert!(!ok2);
        assert_eq!(attempts2.load(Ordering::SeqCst), 2);

        let attempts3 = AtomicUsize::new(0);
        let (ok3, _) = run_with_retry(false, || {
            attempts3.fetch_add(1, Ordering::SeqCst);
            async { (false, 5000) }
        })
        .await;
        assert!(!ok3);
        assert_eq!(attempts3.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn priority_cold_gate_prevents_fast_secondary_from_preempting_selected_fallback_primary()
    {
        use crate::policy_groups::{
            CompiledGroups, GroupType, PolicyContext, PolicyEndpoint, ProxyGroup,
        };
        use crate::routing::{PolicyTarget, ResolvedTarget};
        use std::collections::BTreeMap;

        let url = "https://www.gstatic.com/generate_204";
        let endpoints = vec![
            PolicyEndpoint {
                id: "ep_fast".into(),
                name: "fast".into(),
            },
            PolicyEndpoint {
                id: "ep_slow".into(),
                name: "slow".into(),
            },
        ];
        let mk = |name: &str, kind: GroupType, proxies: &[&str], u: Option<&str>| ProxyGroup {
            name: name.into(),
            kind,
            proxies: proxies.iter().map(|s| (*s).into()).collect(),
            url: u.map(str::to_owned),
            interval: Some(30),
            tolerance: Some(0),
            timeout: Some(5000),
            default_selected: None,
            strategy: None,
            lazy: false,
            hidden: false,
            disable_udp: false,
        };
        let groups = vec![
            mk("Sel", GroupType::Select, &["ep_fast", "ep_slow"], None),
            mk("UnpinnedRegion", GroupType::Select, &["ep_fast"], None),
            mk(
                "Auto",
                GroupType::UrlTest,
                &["ep_fast", "ep_slow"],
                Some(url),
            ),
            mk("FB", GroupType::Fallback, &["Sel", "Auto"], Some(url)),
        ];
        let selections = BTreeMap::from([("Sel".to_owned(), "ep_slow".to_owned())]);
        let compiled = CompiledGroups::compile(
            &groups,
            &selections,
            PolicyContext {
                endpoints: &endpoints,
                selected_endpoint: Some("ep_slow"),
                legacy_server: false,
            },
        )
        .expect("compile");
        let health = compiled.health();
        let priority: BTreeSet<String> = compiled.active_selected_endpoints();
        assert!(priority.contains("ep_slow"));
        assert!(!priority.contains("ep_fast"));

        let targets = compiled.probe_targets();
        assert_eq!(targets[0].endpoint_id, "ep_slow");

        let mut dipped_to_fast = false;
        run_probe_schedule(
            &health,
            targets.clone(),
            &priority,
            |target, _| async move {
                if target.endpoint_id == "ep_fast" {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    (true, 40)
                } else {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                    (true, 180)
                }
            },
            || {
                let chosen = compiled.resolve_target_readonly(&PolicyTarget::Group("FB".into()));
                if chosen == ResolvedTarget::Endpoint("ep_fast".into()) {
                    dipped_to_fast = true;
                }
            },
        )
        .await;
        assert!(!dipped_to_fast, "must not preempt cold selected primary");
        assert_eq!(
            compiled.resolve_target_readonly(&PolicyTarget::Group("FB".into())),
            ResolvedTarget::Endpoint("ep_slow".into())
        );

        let compiled_fail = CompiledGroups::compile(
            &groups,
            &selections,
            PolicyContext {
                endpoints: &endpoints,
                selected_endpoint: Some("ep_slow"),
                legacy_server: false,
            },
        )
        .expect("compile fail");
        let health_fail = compiled_fail.health();
        run_probe_schedule(
            &health_fail,
            targets,
            &priority,
            |target, _| async move {
                if target.endpoint_id == "ep_fast" {
                    (true, 40)
                } else {
                    (false, 5000)
                }
            },
            || {},
        )
        .await;
        assert_eq!(
            compiled_fail.resolve_target_readonly(&PolicyTarget::Group("FB".into())),
            ResolvedTarget::Endpoint("ep_fast".into())
        );
    }
}
