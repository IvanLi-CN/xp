//! Bounded subscription fetch (REQ-SUBSCRIPTION).
//!
//! Only http/https, at most four redirects that never drop TLS or aim at a literal
//! internal address, a hard byte cap, and a whole-request timeout: a feed that lies
//! about its length still cannot grow the daemon's memory without bound.

use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use xp_transport::SocketProtector;

#[path = "fetch_protected.rs"]
pub(crate) mod fetch_protected;

/// Optional socket protection for subscription and external-resource fetches (ADR 0057).
#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    pub protector: Option<Arc<dyn SocketProtector>>,
    pub dns_upstream: Option<SocketAddr>,
    /// `proxy-server-nameserver` used for proxy endpoint and control-plane lookups.
    pub proxy_server_nameserver: Vec<String>,
    /// `proxy-server-nameserver-policy` used to select a per-host resolver.
    pub dns_policy: BTreeMap<String, Vec<String>>,
    /// Bootstrap resolvers for hostname entries inside `dns_policy`.
    pub default_nameserver: Vec<String>,
    /// Skips built-in external rule-provider/GeoIP downloads during offline projection tests.
    pub skip_builtin_external_fetch: bool,
}

/// Hard cap on a subscription body. A larger feed is rejected, not truncated.
pub const MAX_SUBSCRIPTION_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_GEOIP_BYTES: usize = 16 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const GEOIP_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const MAX_REDIRECTS: usize = 4;

/// Fetches a subscription body as UTF-8 text.
pub async fn fetch_text(url: &str) -> Result<String> {
    fetch_text_with_headers(url, &[]).await
}

/// Fetches with request headers. The daemon sends its device label and build; a feed that
/// ignores them is unaffected, because both are advisory.
pub async fn fetch_text_with_headers(url: &str, headers: &[(String, String)]) -> Result<String> {
    fetch_text_with_options(url, headers, &FetchOptions::default()).await
}

/// Fetches a subscription body with explicit `no_proxy` and optional socket protection.
pub async fn fetch_text_with_options(
    url: &str,
    headers: &[(String, String)],
    options: &FetchOptions,
) -> Result<String> {
    let body = fetch_bytes(
        url,
        headers,
        MAX_SUBSCRIPTION_BYTES,
        FETCH_TIMEOUT,
        true,
        options,
    )
    .await?;
    String::from_utf8(body).context("subscription is not utf-8")
}

/// Fetches a profile-controlled resource (proxy/rule provider) that must not reach internal
/// addresses, including through a redirect.
pub async fn fetch_text_with_headers_public(
    url: &str,
    headers: &[(String, String)],
) -> Result<String> {
    fetch_text_with_options_public(url, headers, &FetchOptions::default()).await
}

/// Protected variant of [`fetch_text_with_headers_public`].
pub async fn fetch_text_with_options_public(
    url: &str,
    headers: &[(String, String)],
    options: &FetchOptions,
) -> Result<String> {
    let body = fetch_bytes(
        url,
        headers,
        MAX_SUBSCRIPTION_BYTES,
        FETCH_TIMEOUT,
        false,
        options,
    )
    .await?;
    String::from_utf8(body).context("subscription is not utf-8")
}

/// Same policy as [`fetch_text_with_headers_public`], with a smaller body cap for callers
/// that already reserved part of a shared byte budget.
pub(crate) async fn fetch_text_with_headers_public_bounded(
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    options: &FetchOptions,
) -> Result<String> {
    let cap = max_bytes.min(MAX_SUBSCRIPTION_BYTES);
    ensure!(cap > 0, "provider body cap is zero");
    let body = fetch_bytes(url, headers, cap, FETCH_TIMEOUT, false, options).await?;
    String::from_utf8(body).context("subscription is not utf-8")
}

pub(crate) async fn fetch_text_with_headers_public_bounded_timeout(
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
    options: &FetchOptions,
) -> Result<String> {
    let cap = max_bytes.min(MAX_SUBSCRIPTION_BYTES);
    ensure!(cap > 0, "provider body cap is zero");
    let body = fetch_bytes(url, headers, cap, timeout, false, options).await?;
    String::from_utf8(body).context("subscription is not utf-8")
}

/// Fetches the GeoIP MMDB referenced by a Mihomo profile. It has a larger cap and timeout
/// than a subscription body because the database is several megabytes.
pub async fn fetch_geoip_bytes_public(
    url: &str,
    headers: &[(String, String)],
    options: &FetchOptions,
) -> Result<Vec<u8>> {
    fetch_bytes(url, headers, MAX_GEOIP_BYTES, GEOIP_TIMEOUT, false, options).await
}

pub(crate) async fn fetch_geoip_bytes_public_timeout(
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
    options: &FetchOptions,
) -> Result<Vec<u8>> {
    fetch_bytes(url, headers, MAX_GEOIP_BYTES, timeout, false, options).await
}

async fn fetch_bytes(
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
    allow_internal_initial: bool,
    options: &FetchOptions,
) -> Result<Vec<u8>> {
    let mut current = url::Url::parse(url).context("parse subscription url")?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut hops = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!("subscription request timed out");
        }
        let (status, location, body) = if let Some(protector) = options.protector.as_deref() {
            match tokio::time::timeout(
                remaining,
                fetch_protected::fetch_once(
                    &current,
                    headers,
                    max_bytes,
                    protector,
                    options.dns_upstream,
                    &options.proxy_server_nameserver,
                    &options.dns_policy,
                    &options.default_nameserver,
                    allow_internal_initial && hops == 0,
                ),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => bail!("subscription request timed out"),
            }
        } else {
            let resolved = match tokio::time::timeout(
                remaining,
                validate_target(&current, allow_internal_initial && hops == 0),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => bail!("subscription request timed out"),
            };
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("subscription request timed out");
            }
            let mut builder = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
            if let Some((host, addresses)) = &resolved {
                builder = builder.resolve_to_addrs(host, addresses);
            }
            let client = builder
                .build()
                .map_err(reqwest::Error::without_url)
                .context("build subscription client")?;
            let mut request = client.get(current.clone()).timeout(remaining);
            for (name, value) in headers {
                request = request.header(name.as_str(), value.as_str());
            }
            let mut response = request
                .send()
                .await
                .map_err(reqwest::Error::without_url)
                .context("fetch subscription")?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                (status.as_u16(), location, Vec::new())
            } else {
                if !status.is_success() {
                    bail!("subscription returned HTTP {}", status.as_u16());
                }
                if let Some(length) = response.content_length()
                    && length > max_bytes as u64
                {
                    bail!("subscription declares {length} bytes, over the {max_bytes} byte cap");
                }
                let mut body = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .context("read subscription body")?
                {
                    if body.len() + chunk.len() > max_bytes {
                        bail!("subscription is over the {max_bytes} byte cap");
                    }
                    body.extend_from_slice(&chunk);
                }
                return Ok(body);
            }
        };
        if (300..400).contains(&status) {
            let Some(location) = location else {
                bail!("subscription redirect has no Location");
            };
            if hops >= MAX_REDIRECTS {
                bail!("subscription has too many redirects");
            }
            let next = current
                .join(&location)
                .context("invalid subscription redirect")?;
            if !matches!(next.scheme(), "http" | "https") {
                bail!("subscription redirect must stay on http or https");
            }
            if current.scheme() == "https" && next.scheme() == "http" {
                bail!("subscription redirect must not drop TLS");
            }
            hops += 1;
            current = next;
            continue;
        }
        return Ok(body);
    }
}

async fn validate_target(
    url: &url::Url,
    allow_internal_initial: bool,
) -> Result<Option<(String, Vec<SocketAddr>)>> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "subscription url must be http or https"
    );
    match url.host() {
        Some(url::Host::Ipv4(address)) => {
            if !allow_internal_initial {
                ensure!(
                    !is_internal_v4(address),
                    "subscription url must not target an internal address"
                );
            }
            Ok(None)
        }
        Some(url::Host::Ipv6(address)) => {
            if !allow_internal_initial {
                ensure!(
                    !is_internal_v6(address),
                    "subscription url must not target an internal address"
                );
            }
            Ok(None)
        }
        Some(url::Host::Domain(host)) => {
            let port = url.port_or_known_default().unwrap_or(443);
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
                .await
                .context("resolve subscription host")?
                .collect();
            ensure!(
                !addresses.is_empty(),
                "subscription host resolved to no address"
            );
            if !allow_internal_initial {
                ensure!(
                    !addresses.iter().any(|address| is_internal_ip(address.ip())),
                    "subscription url host resolves to an internal address"
                );
            }
            Ok(Some((host.to_owned(), addresses)))
        }
        None => bail!("subscription url has no host"),
    }
}

pub(crate) fn is_internal_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_internal_v4(address),
        IpAddr::V6(address) => is_internal_v6(address),
    }
}

fn is_internal_v4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_multicast()
        || address.is_unspecified()
        || octets[0] == 0
        // 100.64.0.0/10 carrier-grade NAT is never a public subscription origin.
        || (octets[0] == 100 && (64..128).contains(&octets[1]))
}

fn is_internal_v6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    address.is_loopback()
        || address.is_unspecified()
        || address.is_multicast()
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xfe00) == 0xfc00
        || address.to_ipv4_mapped().is_some_and(is_internal_v4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut scratch = [0u8; 1024];
                let _ = stream.read(&mut scratch).await;
                let _ = stream.write_all(&response).await;
            }
        });
        format!("http://{address}/sub")
    }

    #[tokio::test]
    async fn fetches_the_body() {
        let url = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nproxies".to_vec()).await;
        assert_eq!(fetch_text(&url).await.expect("fetch"), "proxies");
    }

    #[tokio::test]
    async fn rejects_a_declared_oversize_body() {
        let url = serve(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_SUBSCRIPTION_BYTES + 1
            )
            .into_bytes(),
        )
        .await;
        let error = fetch_text(&url).await.expect_err("must reject");
        assert!(error.to_string().contains("over the"), "{error}");
    }

    #[tokio::test]
    async fn rejects_an_undeclared_oversize_body() {
        let url = serve(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                "a".repeat(MAX_SUBSCRIPTION_BYTES + 1)
            )
            .into_bytes(),
        )
        .await;
        let error = fetch_text(&url).await.expect_err("must reject");
        assert!(error.to_string().contains("over the"), "{error}");
    }

    #[tokio::test]
    async fn rejects_an_error_status() {
        let url = serve(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()).await;
        let error = fetch_text(&url).await.expect_err("must reject");
        assert!(error.to_string().contains("404"), "{error}");
    }

    #[test]
    fn rejects_a_non_http_scheme() {
        let error = tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(fetch_text("file:///etc/shadow"))
            .expect_err("must reject");
        assert!(error.to_string().contains("http or https"), "{error}");
    }

    #[tokio::test]
    async fn refuses_a_redirect_to_an_internal_address() {
        let redirect = concat!(
            "HTTP/1.1 302 Found\r\n",
            "Location: http://127.0.0.1:9/feed.yaml\r\n",
            "Content-Length: 0\r\n\r\n"
        );
        let url = serve(redirect.as_bytes().to_vec()).await;
        let error = fetch_text(&url).await.expect_err("must reject");
        // The policy message is the redirect's cause, not the outer context, so the whole
        // chain has to be inspected.
        let chain = format!("{error:#}");
        assert!(chain.contains("internal address"), "{chain}");
    }

    #[tokio::test]
    async fn public_fetch_refuses_an_internal_initial_url() {
        let error = fetch_text_with_headers_public("http://127.0.0.1:9/feed.yaml", &[])
            .await
            .expect_err("must reject");
        assert!(
            format!("{error:#}").contains("internal address"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn reqwest_error_redacts_subscription_token_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let secret_url = format!("http://127.0.0.1:{port}/api/sub/secret-sub-token-999/xp-client");
        let error = fetch_bytes(
            &secret_url,
            &[],
            1024,
            Duration::from_secs(2),
            true,
            &FetchOptions::default(),
        )
        .await
        .expect_err("closed port must fail");
        let rendered = format!("{error:#}");
        assert!(!rendered.contains("secret-sub-token-999"), "{rendered}");
        assert!(!rendered.contains("/api/sub/"), "{rendered}");
    }
}
