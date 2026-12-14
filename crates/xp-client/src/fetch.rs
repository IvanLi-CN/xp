//! Bounded subscription fetch (REQ-SUBSCRIPTION).
//!
//! Only http/https, at most four redirects, a hard byte cap, and a whole-request
//! timeout: a feed that lies about its length still cannot grow the daemon's
//! memory without bound.

use anyhow::{Context, Result, bail};
use std::time::Duration;

/// Hard cap on a subscription body. A larger feed is rejected, not truncated.
pub const MAX_SUBSCRIPTION_BYTES: usize = 2 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: usize = 4;

/// Fetches a subscription body as UTF-8 text.
pub async fn fetch_text(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url).context("parse subscription url")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("subscription url must be http or https");
    }
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
        .build()
        .context("build subscription client")?;
    let mut response = client
        .get(parsed)
        .send()
        .await
        .context("fetch subscription")?;
    let status = response.status();
    if !status.is_success() {
        bail!("subscription returned HTTP {}", status.as_u16());
    }
    if let Some(length) = response.content_length()
        && length > MAX_SUBSCRIPTION_BYTES as u64
    {
        bail!("subscription declares {length} bytes, over the {MAX_SUBSCRIPTION_BYTES} byte cap");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("read subscription body")? {
        if body.len() + chunk.len() > MAX_SUBSCRIPTION_BYTES {
            bail!("subscription is over the {MAX_SUBSCRIPTION_BYTES} byte cap");
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).context("subscription is not utf-8")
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
}
