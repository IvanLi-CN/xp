//! One-request-per-connection HTTP/1.1 transport for the management surface.
//!
//! The page polls `/api/status` every two seconds and every other endpoint answers in one
//! shot, so there is no keep-alive, no chunked body and no pipelining. What the daemon needs
//! instead is a hard bound on how much one unauthenticated peer can make it buffer.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Cap on a whole request: a peer that announces a huge body cannot grow this process.
pub(crate) const MAX_BODY: usize = 1 << 20;
/// A request must arrive in full inside this window, for the same reason.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A response must leave inside the same bounded window: an unauthenticated peer that asks
/// for the page and never drains its socket must not hold a connection permit forever.
pub(crate) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).context("invalid json body")
    }
}

/// Reads one request. `None` means the peer closed before sending anything.
pub(crate) async fn read_request(stream: &mut TcpStream) -> Result<Option<Request>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut searched = 0;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..n]);
        anyhow::ensure!(buffer.len() <= MAX_BODY, "request too large");
        let Some(head_end) = find_head_end(&buffer, &mut searched) else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        // `content-length` is the peer's number. Summing it unchecked wraps in the
        // release profile, and the wrapped total then slices with start > end.
        let total = head_end
            .checked_add(4)
            .and_then(|head| head.checked_add(content_length))
            .context("body too large")?;
        anyhow::ensure!(total <= MAX_BODY, "body too large");
        while buffer.len() < total {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
            anyhow::ensure!(buffer.len() <= MAX_BODY, "body too large");
        }
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts
            .next()
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_owned();
        let headers = lines
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                Some((key.trim().to_owned(), value.trim().to_owned()))
            })
            .collect();
        let body = buffer[head_end + 4..total.min(buffer.len())].to_vec();
        return Ok(Some(Request {
            method,
            path,
            headers,
            body,
        }));
    }
}

/// Searches only the bytes appended since the previous call, overlapping by three bytes so a
/// terminator split across two reads is still found. Without the cursor an unauthenticated
/// peer could make one connection cost O(n²) in the allowed megabyte.
fn find_head_end(buffer: &[u8], searched: &mut usize) -> Option<usize> {
    let start = (*searched).saturating_sub(3);
    if let Some(offset) = buffer[start..]
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
    {
        return Some(start + offset);
    }
    *searched = buffer.len();
    None
}

async fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write_response(stream, &head, body).await
}

pub(crate) async fn respond_json(
    stream: &mut TcpStream,
    status: &str,
    body: &Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    respond(stream, status, "application/json", &body).await
}

pub(crate) async fn respond_html(
    stream: &mut TcpStream,
    body: &[u8],
    policy: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nContent-Security-Policy: {policy}\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    write_response(stream, &head, body).await
}

async fn write_response(stream: &mut TcpStream, head: &str, body: &[u8]) -> std::io::Result<()> {
    let write = async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await
    };
    tokio::time::timeout(RESPONSE_TIMEOUT, write)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "response timed out"))?
}

/// Compares two secrets without returning early on the first differing byte. Length is not
/// treated as secret: it is fixed by the token file.
pub(crate) fn secret_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_end_of_the_head_after_a_short_read() {
        let mut searched = 0;
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n", &mut searched), None);
        assert_eq!(searched, 16);
        assert_eq!(
            find_head_end(b"GET / HTTP/1.1\r\n\r\n", &mut searched),
            Some(14)
        );
    }

    #[test]
    fn compares_secrets_without_leaking_their_length() {
        assert!(secret_eq(b"token", b"token"));
        assert!(!secret_eq(b"token", b"toke"));
        assert!(!secret_eq(b"", b"t"));
    }
}
