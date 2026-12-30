//! Direct-first, proxy-fallback fetcher for built-in public blueprint resources.

use crate::config::{Endpoint, build_pool_with_protector, resolve_address_with_upstream};
use crate::fetch::{
    FetchOptions, MAX_GEOIP_BYTES, MAX_REDIRECTS, MAX_SUBSCRIPTION_BYTES,
    fetch_geoip_bytes_public_timeout, fetch_text_with_headers_public_bounded_timeout,
    is_internal_ip,
};
use anyhow::{Context, Result, bail, ensure};
use hyper_util::rt::TokioIo;
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use xp_transport::{Pool, Target};

const DIRECT_RULE_TIMEOUT: Duration = Duration::from_secs(6);
const DIRECT_GEOIP_TIMEOUT: Duration = Duration::from_secs(15);
const PROXY_RULE_TIMEOUT: Duration = Duration::from_secs(20);
const PROXY_GEOIP_TIMEOUT: Duration = Duration::from_secs(90);
const PROXY_POOL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PROXY_TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_BOOTSTRAP_DNS: &str = "1.1.1.1:53";

enum FetchFailure {
    Terminal(anyhow::Error),
    Proxy(anyhow::Error),
    Origin(anyhow::Error),
}

#[cfg(test)]
impl FetchFailure {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Terminal(err) | Self::Proxy(err) | Self::Origin(err) => err,
        }
    }
}

#[cfg(test)]
pub(crate) async fn fetch_bytes_via_pool(
    pool: &Pool,
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    fetch_bytes_via_pool_classified(pool, url, headers, max_bytes, timeout)
        .await
        .map_err(FetchFailure::into_anyhow)
}

async fn fetch_bytes_via_pool_classified(
    pool: &Pool,
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
) -> std::result::Result<Vec<u8>, FetchFailure> {
    let mut current = url::Url::parse(url)
        .context("parse resource url")
        .map_err(FetchFailure::Terminal)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut hops = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(FetchFailure::Origin(anyhow::anyhow!(
                "proxied resource request timed out"
            )));
        }
        let connect_timeout = remaining.min(PROXY_TUNNEL_CONNECT_TIMEOUT);
        let (status, location, body) = match tokio::time::timeout(
            remaining,
            fetch_once_via_pool(pool, &current, headers, max_bytes, connect_timeout),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                return Err(FetchFailure::Origin(anyhow::anyhow!(
                    "proxied resource request timed out"
                )));
            }
        };
        if (300..400).contains(&status) {
            let Some(location) = location else {
                return Err(FetchFailure::Terminal(anyhow::anyhow!(
                    "resource redirect has no Location"
                )));
            };
            if hops >= MAX_REDIRECTS {
                return Err(FetchFailure::Terminal(anyhow::anyhow!(
                    "resource has too many redirects"
                )));
            }
            let next = current
                .join(&location)
                .context("invalid resource redirect")
                .map_err(FetchFailure::Terminal)?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(FetchFailure::Terminal(anyhow::anyhow!(
                    "resource redirect must stay on http or https"
                )));
            }
            if current.scheme() == "https" && next.scheme() == "http" {
                return Err(FetchFailure::Terminal(anyhow::anyhow!(
                    "resource redirect must not drop TLS"
                )));
            }
            hops += 1;
            current = next;
            continue;
        }
        return Ok(body);
    }
}

async fn fetch_once_via_pool(
    pool: &Pool,
    url: &url::Url,
    headers: &[(String, String)],
    max_bytes: usize,
    connect_timeout: Duration,
) -> std::result::Result<(u16, Option<String>, Vec<u8>), FetchFailure> {
    let scheme = url.scheme();
    if !matches!(scheme, "http" | "https") {
        return Err(FetchFailure::Terminal(anyhow::anyhow!(
            "resource url must be http or https"
        )));
    }
    let host = url
        .host_str()
        .context("resource url has no host")
        .map_err(FetchFailure::Terminal)?;
    let bare_host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare_host.parse::<IpAddr>()
        && is_internal_ip(ip)
    {
        return Err(FetchFailure::Terminal(anyhow::anyhow!(
            "resource url must not target an internal address"
        )));
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let authority = if bare_host.contains(':') {
        format!("[{bare_host}]:{port}")
    } else if url.port().is_some() {
        format!("{bare_host}:{port}")
    } else {
        bare_host.to_owned()
    };
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut request = http::Request::builder()
        .method(http::Method::GET)
        .uri(path)
        .header(http::header::HOST, authority)
        .header(http::header::CONNECTION, "close");
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let request = request
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .context("build proxied request")
        .map_err(FetchFailure::Terminal)?;
    let flow = match tokio::time::timeout(
        connect_timeout,
        pool.connect(&Target::new(bare_host.to_owned(), port)),
    )
    .await
    {
        Ok(Ok(flow)) => flow,
        Ok(Err(xp_transport::TransportError::TargetRejected(msg))) => {
            return Err(FetchFailure::Origin(anyhow::anyhow!(
                "target rejected: {msg}"
            )));
        }
        Ok(Err(err)) => {
            return Err(FetchFailure::Proxy(anyhow::anyhow!(
                "proxy tunnel failed: {err}"
            )));
        }
        Err(_) => {
            return Err(FetchFailure::Proxy(anyhow::anyhow!(
                "proxy tunnel connect timed out"
            )));
        }
    };
    let result = if scheme == "https" {
        let connector =
            crate::fetch::fetch_protected::tls_connector().map_err(FetchFailure::Terminal)?;
        let server_name = rustls::pki_types::ServerName::try_from(bare_host.to_owned())
            .context("invalid TLS server name")
            .map_err(FetchFailure::Terminal)?;
        let tls = connector
            .connect(server_name, flow)
            .await
            .context("proxied TLS handshake failed")
            .map_err(FetchFailure::Origin)?;
        crate::fetch::fetch_protected::send_http1(TokioIo::new(tls), request, max_bytes).await
    } else {
        crate::fetch::fetch_protected::send_http1(TokioIo::new(flow), request, max_bytes).await
    };
    result.map_err(|err| {
        if is_terminal_policy_error(&err) || is_origin_http_error(&err) {
            FetchFailure::Terminal(err)
        } else {
            FetchFailure::Origin(err)
        }
    })
}

pub(crate) struct ExternalFetcher {
    headers: Vec<(String, String)>,
    fetch_options: FetchOptions,
    endpoints: Vec<Endpoint>,
    proxy_state: Mutex<ProxyPoolState>,
    direct_failed: AtomicBool,
    deadline: Option<tokio::time::Instant>,
}

#[derive(Default)]
struct ProxyPoolState {
    cached: Option<(usize, Arc<Pool>)>,
    failed_indices: BTreeSet<usize>,
    next_index: usize,
}

fn is_terminal_policy_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("byte cap")
        || msg.contains("body cap is zero")
        || msg.contains("not utf-8")
        || msg.contains("too many redirects")
        || msg.contains("redirect has no Location")
        || msg.contains("must stay on http or https")
        || msg.contains("must be http or https")
        || msg.contains("must not drop TLS")
        || msg.contains("must not target an internal address")
}

fn is_direct_terminal_http_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("subscription returned HTTP 400")
        || msg.contains("subscription returned HTTP 404")
        || msg.contains("subscription returned HTTP 410")
}

fn is_origin_http_error(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains("subscription returned HTTP ")
}

impl ExternalFetcher {
    pub(crate) fn new(
        headers: Vec<(String, String)>,
        fetch_options: FetchOptions,
        endpoints: Vec<Endpoint>,
    ) -> Self {
        let direct_endpoints = endpoints
            .into_iter()
            .filter(|ep| ep.server.dialer_proxy.is_none())
            .collect();
        Self {
            headers,
            fetch_options,
            endpoints: direct_endpoints,
            proxy_state: Mutex::new(ProxyPoolState::default()),
            direct_failed: AtomicBool::new(false),
            deadline: None,
        }
    }

    pub(crate) fn with_overall_timeout(mut self, timeout: Duration) -> Self {
        self.deadline = Some(tokio::time::Instant::now() + timeout);
        self
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
    }

    fn bounded_timeout(&self, requested: Duration) -> Result<Duration> {
        let Some(deadline) = self.deadline else {
            return Ok(requested);
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!("blueprint resource fetch exceeded overall timeout");
        }
        Ok(requested.min(remaining))
    }

    pub(crate) async fn fetch_text_bounded(&self, url: &str, max_bytes: usize) -> Result<String> {
        let cap = max_bytes.min(MAX_SUBSCRIPTION_BYTES);
        ensure!(cap > 0, "provider body cap is zero");
        if !self.direct_failed.load(Ordering::Acquire) {
            let direct_timeout = self.bounded_timeout(DIRECT_RULE_TIMEOUT)?;
            match fetch_text_with_headers_public_bounded_timeout(
                url,
                &self.headers,
                cap,
                direct_timeout,
                &self.fetch_options,
            )
            .await
            {
                Ok(text) => return Ok(text),
                Err(err)
                    if is_terminal_policy_error(&err) || is_direct_terminal_http_error(&err) =>
                {
                    return Err(err);
                }
                Err(_) => self.direct_failed.store(true, Ordering::Release),
            }
        }
        let body = self
            .fetch_via_fallback_pools(url, cap, PROXY_RULE_TIMEOUT)
            .await?;
        String::from_utf8(body).context("resource is not utf-8")
    }

    pub(crate) async fn fetch_geoip_bytes(&self, url: &str) -> Result<Vec<u8>> {
        if !self.direct_failed.load(Ordering::Acquire) {
            let direct_timeout = self.bounded_timeout(DIRECT_GEOIP_TIMEOUT)?;
            match fetch_geoip_bytes_public_timeout(
                url,
                &self.headers,
                direct_timeout,
                &self.fetch_options,
            )
            .await
            {
                Ok(bytes) => return Ok(bytes),
                Err(err)
                    if is_terminal_policy_error(&err) || is_direct_terminal_http_error(&err) =>
                {
                    return Err(err);
                }
                Err(_) => self.direct_failed.store(true, Ordering::Release),
            }
        }
        self.fetch_via_fallback_pools(url, MAX_GEOIP_BYTES, PROXY_GEOIP_TIMEOUT)
            .await
    }

    async fn fetch_via_fallback_pools(
        &self,
        url: &str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        if self.endpoints.is_empty() {
            bail!("direct fetch failed and no proxy endpoints are available");
        }
        let mut last_err = anyhow::anyhow!("all proxy endpoints failed");
        let mut tried_local: BTreeSet<usize> = BTreeSet::new();
        loop {
            let cached = {
                let state = self.proxy_state.lock().await;
                state
                    .cached
                    .clone()
                    .filter(|(cid, _)| !tried_local.contains(cid))
            };
            if let Some((cid, pool)) = cached {
                tried_local.insert(cid);
                let budget = self.bounded_timeout(timeout)?;
                match fetch_bytes_via_pool_classified(&pool, url, &self.headers, max_bytes, budget)
                    .await
                {
                    Ok(body) => {
                        self.proxy_state.lock().await.failed_indices.remove(&cid);
                        return Ok(body);
                    }
                    Err(FetchFailure::Terminal(err)) => {
                        self.proxy_state.lock().await.failed_indices.remove(&cid);
                        return Err(err);
                    }
                    Err(FetchFailure::Origin(err)) => {
                        last_err = err;
                        continue;
                    }
                    Err(FetchFailure::Proxy(err)) => {
                        last_err = err;
                        let mut state = self.proxy_state.lock().await;
                        if state.cached.as_ref().is_some_and(|(i, _)| *i == cid) {
                            state.cached = None;
                        }
                        state.failed_indices.insert(cid);
                        continue;
                    }
                }
            }
            let Some(idx) = ({
                let mut state = self.proxy_state.lock().await;
                let mut picked = None;
                for _ in 0..self.endpoints.len() {
                    let candidate = state.next_index % self.endpoints.len();
                    state.next_index = state.next_index.wrapping_add(1);
                    if tried_local.contains(&candidate) || state.failed_indices.contains(&candidate)
                    {
                        continue;
                    }
                    picked = Some(candidate);
                    break;
                }
                picked
            }) else {
                break;
            };
            tried_local.insert(idx);
            let budget = self.bounded_timeout(timeout)?;
            let endpoint = &self.endpoints[idx];
            let pool = match self.build_pool(endpoint, budget).await {
                Ok(pool) => Arc::new(pool),
                Err(err) => {
                    last_err = err;
                    self.proxy_state.lock().await.failed_indices.insert(idx);
                    continue;
                }
            };
            let budget = self.bounded_timeout(timeout)?;
            match fetch_bytes_via_pool_classified(&pool, url, &self.headers, max_bytes, budget)
                .await
            {
                Ok(body) => {
                    let mut state = self.proxy_state.lock().await;
                    state.failed_indices.remove(&idx);
                    state.cached = Some((idx, pool));
                    return Ok(body);
                }
                Err(FetchFailure::Terminal(err)) => {
                    return Err(err);
                }
                Err(FetchFailure::Origin(err)) => {
                    last_err = err;
                }
                Err(FetchFailure::Proxy(err)) => {
                    last_err = err;
                    self.proxy_state.lock().await.failed_indices.insert(idx);
                }
            }
        }
        Err(last_err)
    }

    async fn build_pool(&self, endpoint: &Endpoint, budget: Duration) -> Result<Pool> {
        let upstream = self.fetch_options.dns_upstream.unwrap_or_else(|| {
            DEFAULT_BOOTSTRAP_DNS
                .parse::<SocketAddr>()
                .expect("default bootstrap dns")
        });
        let allow_system = self.fetch_options.protector.is_none();
        let remote = tokio::time::timeout(
            PROXY_POOL_CONNECT_TIMEOUT.min(budget),
            resolve_address_with_upstream(
                &endpoint.server.address,
                upstream,
                self.fetch_options.protector.as_deref(),
                allow_system,
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("resolve {} timed out", endpoint.name))??;
        build_pool_with_protector(
            &endpoint.server,
            remote,
            self.fetch_options.protector.clone(),
        )
    }
}

#[cfg(test)]
#[path = "fetch_proxy_tests.rs"]
mod tests;
