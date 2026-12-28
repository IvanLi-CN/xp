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
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::lookup_host;
use tokio::task::JoinSet;
use url::Url;
use xp_transport::{Flow, Pool, Target};

const PROBE_BATCH: usize = 8;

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
    let mut observed_dns = snapshot.dns_route();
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
            let current_dns = snapshot.dns_route();
            if current_dns != observed_dns {
                resolver.clear();
                observed_dns = current_dns;
            }
        }
    }
}

async fn probe_one(snapshot: &RoutingSnapshot, target: &ProbeTarget, health: &HealthRegistry) {
    let direct = target.endpoint_id == DIRECT_PROBE_ID;
    let pool = if direct {
        None
    } else {
        snapshot.pools.get(&target.endpoint_id).cloned()
    };
    if !direct && pool.is_none() {
        health.record(&target.endpoint_id, &target.url, false, 0);
        return;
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
    health.record(
        &target.endpoint_id,
        &target.url,
        matches!(outcome, Ok(true)),
        latency,
    );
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
}
