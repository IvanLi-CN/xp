//! Local DNS responder (ADR 0049).
//!
//! Queries are answered from a bounded cache; misses are forwarded to the configured
//! upstream over a TCP flow through the tunnel. There is no plaintext fallback: when the
//! tunnel is unavailable the responder returns `SERVFAIL`.

use crate::dispatch::Dispatcher;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use xp_transport::Target;

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_TTL: u32 = 30;
const MAX_TTL: u32 = 3600;
const DEFAULT_TTL: u32 = 60;
const MAX_NAME_STEPS: usize = 128;

/// Answer cache and upstream client.
pub struct Resolver {
    upstream: SocketAddr,
    cache_capacity: usize,
    cache: Mutex<HashMap<(String, u16), CacheEntry>>,
    inflight: Mutex<HashMap<(String, u16), Arc<Notify>>>,
}

struct CacheEntry {
    addresses: Vec<IpAddr>,
    expires: Instant,
}

/// One parsed question, plus the offsets needed to echo it.
struct Query {
    id: u16,
    rd: bool,
    name: String,
    qtype: u16,
    question_end: usize,
}

impl Resolver {
    pub fn new(upstream: SocketAddr, cache_capacity: usize) -> Self {
        Self {
            upstream,
            cache_capacity: cache_capacity.max(16),
            cache: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Answers one datagram. Returns `None` only for messages that are not standard queries.
    pub async fn answer(&self, query: &[u8], dispatcher: &Dispatcher) -> Option<Vec<u8>> {
        let parsed = parse_query(query)?;
        if parsed.qtype != TYPE_A && parsed.qtype != TYPE_AAAA {
            return Some(self.forward(query, &parsed, dispatcher).await);
        }
        if let Some(addresses) = self.lookup(&parsed.name, parsed.qtype) {
            return Some(build_response(query, &parsed, &addresses, DEFAULT_TTL));
        }
        let key = (parsed.name.clone(), parsed.qtype);
        let waiter = {
            let mut inflight = self.inflight.lock().expect("inflight");
            match inflight.get(&key) {
                Some(existing) => Some(existing.clone()),
                None => {
                    inflight.insert(key.clone(), Arc::new(Notify::new()));
                    None
                }
            }
        };
        if let Some(existing) = waiter {
            existing.notified().await;
            if let Some(addresses) = self.lookup(&parsed.name, parsed.qtype) {
                return Some(build_response(query, &parsed, &addresses, DEFAULT_TTL));
            }
        }
        let response = self.fetch(query, &parsed, dispatcher).await;
        let notify = self.inflight.lock().expect("inflight").remove(&key);
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
        Some(response)
    }

    fn lookup(&self, name: &str, qtype: u16) -> Option<Vec<IpAddr>> {
        let mut cache = self.cache.lock().expect("cache");
        let entry = cache.get(&(name.to_owned(), qtype))?;
        if entry.expires <= Instant::now() {
            cache.remove(&(name.to_owned(), qtype));
            return None;
        }
        Some(entry.addresses.clone())
    }

    fn store(&self, name: &str, qtype: u16, addresses: Vec<IpAddr>, ttl: u32) {
        let ttl = ttl.clamp(MIN_TTL, MAX_TTL);
        let mut cache = self.cache.lock().expect("cache");
        if cache.len() >= self.cache_capacity {
            let now = Instant::now();
            cache.retain(|_, entry| entry.expires > now);
            if cache.len() >= self.cache_capacity
                && let Some(key) = cache.keys().next().cloned()
            {
                cache.remove(&key);
            }
        }
        cache.insert(
            (name.to_owned(), qtype),
            CacheEntry {
                addresses,
                expires: Instant::now() + Duration::from_secs(u64::from(ttl)),
            },
        );
    }

    async fn fetch(&self, query: &[u8], parsed: &Query, dispatcher: &Dispatcher) -> Vec<u8> {
        let upstream = tokio::time::timeout(UPSTREAM_TIMEOUT, self.upstream(query, dispatcher))
            .await
            .ok()
            .and_then(Result::ok);
        let Some(response) = upstream else {
            return build_error(query, parsed, 2);
        };
        if let Some((addresses, ttl)) = parse_answers(&response, parsed.qtype) {
            self.store(&parsed.name, parsed.qtype, addresses, ttl);
        }
        response
    }

    async fn forward(&self, query: &[u8], parsed: &Query, dispatcher: &Dispatcher) -> Vec<u8> {
        let upstream = tokio::time::timeout(UPSTREAM_TIMEOUT, self.upstream(query, dispatcher))
            .await
            .ok()
            .and_then(Result::ok);
        upstream.unwrap_or_else(|| build_error(query, parsed, 2))
    }

    async fn upstream(&self, query: &[u8], dispatcher: &Dispatcher) -> io::Result<Vec<u8>> {
        let target = Target::new(self.upstream.ip().to_string(), self.upstream.port());
        let mut flow = dispatcher
            .connect(&target)
            .await
            .map_err(io::Error::other)?;
        let len = u16::try_from(query.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "query too long"))?
            .to_be_bytes();
        flow.write_all(&len).await?;
        flow.write_all(query).await?;
        let mut len_buf = [0u8; 2];
        flow.read_exact(&mut len_buf).await?;
        let mut response = vec![0u8; usize::from(u16::from_be_bytes(len_buf))];
        flow.read_exact(&mut response).await?;
        Ok(response)
    }
}

fn parse_query(message: &[u8]) -> Option<Query> {
    if message.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([message[2], message[3]]);
    if flags & 0x8000 != 0 || (flags >> 11) & 0x0F != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([message[4], message[5]]);
    if qdcount != 1 {
        return None;
    }
    let (name, mut pos) = read_name(message, 12)?;
    if pos + 4 > message.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([message[pos], message[pos + 1]]);
    pos += 4;
    Some(Query {
        id: u16::from_be_bytes([message[0], message[1]]),
        rd: flags & 0x0100 != 0,
        name,
        qtype,
        question_end: pos,
    })
}

/// Reads a possibly compressed name, returning it and the offset after its wire form.
fn read_name(message: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut pos = start;
    let mut end = start;
    let mut jumped = false;
    for _ in 0..MAX_NAME_STEPS {
        let len = *message.get(pos)?;
        if len == 0 {
            if !jumped {
                end = pos + 1;
            }
            return Some((labels.join("."), end));
        }
        if len & 0xC0 == 0xC0 {
            let low = *message.get(pos + 1)?;
            if !jumped {
                end = pos + 2;
            }
            jumped = true;
            pos = ((usize::from(len) & 0x3F) << 8) | usize::from(low);
            continue;
        }
        let label = message.get(pos + 1..pos + 1 + usize::from(len))?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        pos += 1 + usize::from(len);
        if !jumped {
            end = pos;
        }
    }
    None
}

fn build_response(query: &[u8], parsed: &Query, addresses: &[IpAddr], ttl: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(query.len() + addresses.len() * 16 + 12);
    out.extend_from_slice(&parsed.id.to_be_bytes());
    let mut flags = 0x8000u16;
    if parsed.rd {
        flags |= 0x0100;
    }
    flags |= 0x0080;
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(addresses.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..parsed.question_end]);
    for address in addresses {
        out.extend_from_slice(&[0xC0, 0x0C]);
        match address {
            IpAddr::V4(v4) => {
                out.extend_from_slice(&TYPE_A.to_be_bytes());
                out.extend_from_slice(&1u16.to_be_bytes());
                out.extend_from_slice(&ttl.to_be_bytes());
                out.extend_from_slice(&4u16.to_be_bytes());
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.extend_from_slice(&TYPE_AAAA.to_be_bytes());
                out.extend_from_slice(&1u16.to_be_bytes());
                out.extend_from_slice(&ttl.to_be_bytes());
                out.extend_from_slice(&16u16.to_be_bytes());
                out.extend_from_slice(&v6.octets());
            }
        }
    }
    out
}

fn build_error(query: &[u8], parsed: &Query, rcode: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(parsed.question_end + 12);
    out.extend_from_slice(&parsed.id.to_be_bytes());
    let mut flags = 0x8000u16 | u16::from(rcode & 0x0F);
    if parsed.rd {
        flags |= 0x0100;
    }
    flags |= 0x0080;
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..parsed.question_end]);
    out
}

/// Extracts A/AAAA records for `qtype` and the smallest TTL among them.
fn parse_answers(message: &[u8], qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
    if message.len() < 12 {
        return None;
    }
    let ancount = u16::from_be_bytes([message[6], message[7]]);
    let (_, mut pos) = read_name(message, 12)?;
    pos += 4;
    let mut addresses = Vec::new();
    let mut min_ttl = u32::MAX;
    for _ in 0..ancount {
        let (_, next) = read_name(message, pos)?;
        pos = next;
        if pos + 10 > message.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([message[pos], message[pos + 1]]);
        let ttl = u32::from_be_bytes([
            message[pos + 4],
            message[pos + 5],
            message[pos + 6],
            message[pos + 7],
        ]);
        let rdlen = usize::from(u16::from_be_bytes([message[pos + 8], message[pos + 9]]));
        let rdata = pos + 10;
        if rdata + rdlen > message.len() {
            return None;
        }
        if rtype == qtype {
            match (rtype, rdlen) {
                (TYPE_A, 4) => addresses.push(IpAddr::V4(Ipv4Addr::new(
                    message[rdata],
                    message[rdata + 1],
                    message[rdata + 2],
                    message[rdata + 3],
                ))),
                (TYPE_AAAA, 16) => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&message[rdata..rdata + 16]);
                    addresses.push(IpAddr::V6(Ipv6Addr::from(octets)));
                }
                _ => {}
            }
            min_ttl = min_ttl.min(ttl);
        }
        pos = rdata + rdlen;
    }
    if addresses.is_empty() {
        None
    } else {
        Some((addresses, min_ttl.min(MAX_TTL)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut message = Vec::new();
        message.extend_from_slice(&0x1234u16.to_be_bytes());
        message.extend_from_slice(&0x0100u16.to_be_bytes());
        message.extend_from_slice(&1u16.to_be_bytes());
        message.extend_from_slice(&0u16.to_be_bytes());
        message.extend_from_slice(&0u16.to_be_bytes());
        message.extend_from_slice(&0u16.to_be_bytes());
        for label in name.split('.') {
            message.push(label.len() as u8);
            message.extend_from_slice(label.as_bytes());
        }
        message.push(0);
        message.extend_from_slice(&qtype.to_be_bytes());
        message.extend_from_slice(&1u16.to_be_bytes());
        message
    }

    #[test]
    fn parses_and_echoes_the_question() {
        let message = query("example.com", TYPE_A);
        let parsed = parse_query(&message).expect("query");
        assert_eq!(parsed.name, "example.com");
        assert_eq!(parsed.qtype, TYPE_A);
        let response = build_response(
            &message,
            &parsed,
            &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            120,
        );
        assert_eq!(u16::from_be_bytes([response[6], response[7]]), 1);
        let (addresses, ttl) = parse_answers(&response, TYPE_A).expect("answers");
        assert_eq!(addresses.len(), 1);
        assert_eq!(ttl, 120);
        let (name, pos) = read_name(&response, 12).expect("echo");
        assert_eq!(name, "example.com");
        assert_eq!(
            u16::from_be_bytes([response[pos], response[pos + 1]]),
            TYPE_A
        );
    }

    #[test]
    fn builds_servfail_without_answers() {
        let message = query("example.com", TYPE_AAAA);
        let parsed = parse_query(&message).expect("query");
        let response = build_error(&message, &parsed, 2);
        assert_eq!(response[3] & 0x0F, 2);
        assert_eq!(u16::from_be_bytes([response[6], response[7]]), 0);
    }

    #[test]
    fn ignores_responses() {
        let mut message = query("example.com", TYPE_A);
        message[2] |= 0x80;
        assert!(parse_query(&message).is_none());
    }
}
