//! Bounded subscription fetch (REQ-SUBSCRIPTION).
//!
//! Only http/https, at most four redirects that never drop TLS or aim at a literal
//! internal address, a hard byte cap, and a whole-request timeout: a feed that lies
//! about its length still cannot grow the daemon's memory without bound.

use anyhow::{Context, Result, bail};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Hard cap on a subscription body. A larger feed is rejected, not truncated.
pub const MAX_SUBSCRIPTION_BYTES: usize = 2 * 1024 * 1024;
const MAX_GEOIP_BYTES: usize = 16 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const GEOIP_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_REDIRECTS: usize = 4;

/// Fetches a subscription body as UTF-8 text.
pub async fn fetch_text(url: &str) -> Result<String> {
    fetch_text_with_headers(url, &[]).await
}

/// Fetches with request headers. The daemon sends its device label and build; a feed that
/// ignores them is unaffected, because both are advisory.
pub async fn fetch_text_with_headers(url: &str, headers: &[(String, String)]) -> Result<String> {
    let body = fetch_bytes(url, headers, MAX_SUBSCRIPTION_BYTES, FETCH_TIMEOUT).await?;
    String::from_utf8(body).context("subscription is not utf-8")
}

/// Fetches the GeoIP MMDB referenced by a Mihomo profile. It has a larger cap and timeout
/// than a subscription body because the database is several megabytes.
pub async fn fetch_geoip_bytes(url: &str, headers: &[(String, String)]) -> Result<Vec<u8>> {
    fetch_bytes(url, headers, MAX_GEOIP_BYTES, GEOIP_TIMEOUT).await
}

async fn fetch_bytes(
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let parsed = url::Url::parse(url).context("parse subscription url")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("subscription url must be http or https");
    }
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::custom(redirect_policy))
        .build()
        .context("build subscription client")?;
    let mut request = client.get(parsed);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = request.send().await.context("fetch subscription")?;
    let status = response.status();
    if !status.is_success() {
        bail!("subscription returned HTTP {}", status.as_u16());
    }
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        bail!("subscription declares {length} bytes, over the {max_bytes} byte cap");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("read subscription body")? {
        if body.len() + chunk.len() > max_bytes {
            bail!("subscription is over the {max_bytes} byte cap");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Per-hop redirect policy. The initial URL is the operator's choice, but every hop a
/// feed chooses must stay on http/https, must not drop TLS, and must not aim at a
/// literal internal address: the daemon runs as root, so a feed cannot be allowed to
/// steer it into the router's own services. Hostnames are not resolved here, so a
/// redirect to a name that resolves to an internal address is not caught by this check.
fn redirect_policy(attempt: reqwest::redirect::Attempt<'_>) -> reqwest::redirect::Action {
    // `previous()` includes the initial URL, so `len()` counts hops plus one; the limit is
    // reached only once a fifth URL would be followed.
    if attempt.previous().len() > MAX_REDIRECTS {
        return attempt.error("subscription has too many redirects");
    }
    let url = attempt.url();
    if !matches!(url.scheme(), "http" | "https") {
        return attempt.error("subscription redirect must stay on http or https");
    }
    let dropped_tls = url.scheme() == "http"
        && attempt
            .previous()
            .last()
            .is_some_and(|previous| previous.scheme() == "https");
    if dropped_tls {
        return attempt.error("subscription redirect must not drop TLS");
    }
    let internal = match url.host() {
        Some(url::Host::Ipv4(address)) => is_internal_v4(address),
        Some(url::Host::Ipv6(address)) => is_internal_v6(address),
        _ => false,
    };
    if internal {
        return attempt.error("subscription redirect must not target an internal address");
    }
    attempt.follow()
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
}
