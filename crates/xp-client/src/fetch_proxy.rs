//! Direct-first, proxy-fallback fetcher for built-in public blueprint resources.

use crate::config::{Endpoint, build_pool_with_protector, resolve_address_with_upstream};
use crate::fetch::{
    FetchOptions, MAX_GEOIP_BYTES, MAX_REDIRECTS, MAX_SUBSCRIPTION_BYTES,
    fetch_geoip_bytes_public_timeout, fetch_text_with_headers_public_bounded_timeout,
    is_internal_ip,
};
use anyhow::{Context, Result, bail, ensure};
use hyper_util::rt::TokioIo;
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
const DEFAULT_BOOTSTRAP_DNS: &str = "1.1.1.1:53";

pub(crate) async fn fetch_bytes_via_pool(
    pool: &Pool,
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut current = url::Url::parse(url).context("parse resource url")?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut hops = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!("proxied resource request timed out");
        }
        let (status, location, body) = match tokio::time::timeout(
            remaining,
            fetch_once_via_pool(pool, &current, headers, max_bytes),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => bail!("proxied resource request timed out"),
        };
        if (300..400).contains(&status) {
            let Some(location) = location else {
                bail!("resource redirect has no Location");
            };
            if hops >= MAX_REDIRECTS {
                bail!("resource has too many redirects");
            }
            let next = current
                .join(&location)
                .context("invalid resource redirect")?;
            if !matches!(next.scheme(), "http" | "https") {
                bail!("resource redirect must stay on http or https");
            }
            if current.scheme() == "https" && next.scheme() == "http" {
                bail!("resource redirect must not drop TLS");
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
) -> Result<(u16, Option<String>, Vec<u8>)> {
    let scheme = url.scheme();
    ensure!(
        matches!(scheme, "http" | "https"),
        "resource url must be http or https"
    );
    let host = url.host_str().context("resource url has no host")?;
    let bare_host = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        ensure!(
            !is_internal_ip(ip),
            "resource url must not target an internal address"
        );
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
        .context("build proxied request")?;
    let flow = pool
        .connect(&Target::new(bare_host.to_owned(), port))
        .await
        .map_err(|err| anyhow::anyhow!("proxy tunnel failed: {err}"))?;
    if scheme == "https" {
        let connector = crate::fetch::fetch_protected::tls_connector()?;
        let server_name = rustls::pki_types::ServerName::try_from(bare_host.to_owned())
            .context("invalid TLS server name")?;
        let tls = connector
            .connect(server_name, flow)
            .await
            .context("proxied TLS handshake failed")?;
        crate::fetch::fetch_protected::send_http1(TokioIo::new(tls), request, max_bytes).await
    } else {
        crate::fetch::fetch_protected::send_http1(TokioIo::new(flow), request, max_bytes).await
    }
}

pub(crate) struct ExternalFetcher {
    headers: Vec<(String, String)>,
    fetch_options: FetchOptions,
    endpoints: Vec<Endpoint>,
    proxy_state: Mutex<ProxyPoolState>,
    direct_failed: AtomicBool,
}

#[derive(Default)]
struct ProxyPoolState {
    cached: Option<(usize, Arc<Pool>)>,
    next_index: usize,
}

impl ExternalFetcher {
    pub(crate) fn new(
        headers: Vec<(String, String)>,
        fetch_options: FetchOptions,
        endpoints: Vec<Endpoint>,
    ) -> Self {
        Self {
            headers,
            fetch_options,
            endpoints,
            proxy_state: Mutex::new(ProxyPoolState::default()),
            direct_failed: AtomicBool::new(false),
        }
    }

    pub(crate) async fn fetch_text_bounded(&self, url: &str, max_bytes: usize) -> Result<String> {
        let cap = max_bytes.min(MAX_SUBSCRIPTION_BYTES);
        ensure!(cap > 0, "provider body cap is zero");
        if !self.direct_failed.load(Ordering::Acquire) {
            match fetch_text_with_headers_public_bounded_timeout(
                url,
                &self.headers,
                cap,
                DIRECT_RULE_TIMEOUT,
                &self.fetch_options,
            )
            .await
            {
                Ok(text) => return Ok(text),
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
            match fetch_geoip_bytes_public_timeout(
                url,
                &self.headers,
                DIRECT_GEOIP_TIMEOUT,
                &self.fetch_options,
            )
            .await
            {
                Ok(bytes) => return Ok(bytes),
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
        if let Some((idx, pool)) = self.proxy_state.lock().await.cached.clone() {
            match fetch_bytes_via_pool(&pool, url, &self.headers, max_bytes, timeout).await {
                Ok(body) => return Ok(body),
                Err(err) => {
                    last_err = err;
                    let mut state = self.proxy_state.lock().await;
                    if state.cached.as_ref().is_some_and(|(i, _)| *i == idx) {
                        state.cached = None;
                    }
                }
            }
        }
        for _ in 0..self.endpoints.len() {
            let idx = {
                let mut state = self.proxy_state.lock().await;
                let current = state.next_index % self.endpoints.len();
                state.next_index = state.next_index.wrapping_add(1);
                current
            };
            let endpoint = &self.endpoints[idx];
            let pool = match self.build_pool(endpoint).await {
                Ok(pool) => Arc::new(pool),
                Err(err) => {
                    last_err = err;
                    continue;
                }
            };
            match fetch_bytes_via_pool(&pool, url, &self.headers, max_bytes, timeout).await {
                Ok(body) => {
                    self.proxy_state.lock().await.cached = Some((idx, pool));
                    return Ok(body);
                }
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }

    async fn build_pool(&self, endpoint: &Endpoint) -> Result<Pool> {
        let upstream = self.fetch_options.dns_upstream.unwrap_or_else(|| {
            DEFAULT_BOOTSTRAP_DNS
                .parse::<SocketAddr>()
                .expect("default bootstrap dns")
        });
        let allow_system = self.fetch_options.protector.is_none();
        let remote = tokio::time::timeout(
            PROXY_POOL_CONNECT_TIMEOUT,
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
