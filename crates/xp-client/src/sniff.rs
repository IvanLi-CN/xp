//! Bounded TCP protocol sniffer: TLS ClientHello SNI, HTTP/1 Host, HTTP/2 :authority.

use crate::config::{SnifferConfig, SnifferProtocol};
use crate::dns::Resolver;
use crate::profile::ResourceProfile;
use ipnet::IpNet;
use lru::LruCache;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

const FAILURE_TTL: Duration = Duration::from_secs(600);
const FAILURE_THRESHOLD: u32 = 5;
pub(crate) const SNIFF_READ_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SniffOutcome {
    pub domain: Option<String>,
    pub source: Option<&'static str>,
    pub need_more: bool,
}

impl SniffOutcome {
    fn none() -> Self {
        Self {
            domain: None,
            source: None,
            need_more: false,
        }
    }

    fn need_more() -> Self {
        Self {
            domain: None,
            source: None,
            need_more: true,
        }
    }

    fn found(domain: String, source: &'static str) -> Self {
        Self {
            domain: Some(domain),
            source: Some(source),
            need_more: false,
        }
    }
}

pub(crate) struct Sniffer {
    config: SnifferConfig,
    failures: Mutex<LruCache<String, Failure>>,
    buffer_bytes: usize,
}

struct Failure {
    count: u32,
    updated: Instant,
}

impl Sniffer {
    pub(crate) fn new(config: SnifferConfig, profile: ResourceProfile) -> Self {
        let capacity = NonZeroUsize::new(profile.sniffer_failure_entries()).expect("capacity");
        Self {
            config,
            failures: Mutex::new(LruCache::new(capacity)),
            buffer_bytes: profile.sniffer_buffer_bytes(),
        }
    }

    pub(crate) fn buffer_bytes(&self) -> usize {
        self.buffer_bytes
    }

    pub(crate) fn should_sniff(&self, src: Option<IpAddr>, dst: Option<IpAddr>, port: u16) -> bool {
        if !self.config.enable {
            return false;
        }
        if let Some(src) = src
            && address_matches(&self.config.skip_src_address, src)
        {
            return false;
        }
        if let Some(dst) = dst
            && address_matches(&self.config.skip_dst_address, dst)
        {
            return false;
        }
        self.protocol_for_port(port).is_some()
    }

    fn protocol_for_port(&self, port: u16) -> Option<&'static str> {
        let tls = protocol_matches(&self.config.sniff.tls, port, 443);
        let http = protocol_matches(&self.config.sniff.http, port, 80);
        match (tls, http) {
            (true, true) => Some("auto"),
            (true, false) => Some("tls"),
            (false, true) => Some("http"),
            (false, false) => None,
        }
    }

    fn force_domain(&self, host: &str) -> bool {
        self.config
            .force_domain
            .iter()
            .any(|pattern| domain_matches(pattern, host))
    }

    pub(crate) fn skip_domain(&self, host: &str) -> bool {
        self.config
            .skip_domain
            .iter()
            .any(|pattern| domain_matches(pattern, host))
    }

    pub(crate) fn should_override(
        &self,
        host: Option<&str>,
        dest_is_ip: bool,
        sniffed: Option<(&str, &str)>,
    ) -> bool {
        let sniffed_domain = sniffed.map(|(domain, _)| domain);
        if sniffed_domain.is_some_and(|domain| self.force_domain(domain)) {
            return true;
        }
        let protocol_override = sniffed
            .and_then(|(_, source)| match source {
                "tls" => self.config.sniff.tls.override_destination,
                "http" | "http2" => self.config.sniff.http.override_destination,
                _ => None,
            })
            .unwrap_or(self.config.override_destination);
        if let Some(host) = host {
            if self.force_domain(host) || self.config.force_dns_mapping {
                return true;
            }
            return protocol_override;
        }
        self.config.parse_pure_ip && dest_is_ip && protocol_override
    }

    pub(crate) fn failure_skipped(&self, key: &str) -> bool {
        if self.failure_exempt(key) {
            return false;
        }
        let mut failures = self.failures.lock().expect("sniffer failures");
        match failures.get(key) {
            Some(entry) if entry.updated.elapsed() < FAILURE_TTL => entry.count > FAILURE_THRESHOLD,
            Some(_) => {
                failures.pop(key);
                false
            }
            None => false,
        }
    }

    pub(crate) fn record_failure(&self, key: &str) {
        if self.failure_exempt(key) {
            return;
        }
        let now = Instant::now();
        let mut failures = self.failures.lock().expect("sniffer failures");
        let count = match failures.get(key) {
            Some(entry) if entry.updated.elapsed() < FAILURE_TTL => entry.count.saturating_add(1),
            _ => 1,
        };
        failures.put(
            key.to_owned(),
            Failure {
                count,
                updated: now,
            },
        );
    }

    fn failure_exempt(&self, key: &str) -> bool {
        if !self.config.force_domain.is_empty() && key.parse::<IpAddr>().is_ok() {
            return true;
        }
        self.config
            .force_domain
            .iter()
            .any(|p| domain_matches(p, key))
    }

    pub(crate) fn sniff(&self, port: u16, prefix: &[u8]) -> SniffOutcome {
        match self.protocol_for_port(port) {
            Some("tls") => sniff_tls(prefix),
            Some("http") => sniff_http(prefix),
            Some("auto") => {
                if prefix.first() == Some(&0x16) {
                    sniff_tls(prefix)
                } else {
                    sniff_http(prefix)
                }
            }
            _ => SniffOutcome::none(),
        }
    }
}

fn protocol_matches(protocol: &SnifferProtocol, port: u16, default_port: u16) -> bool {
    match &protocol.ports {
        Some(ports) => ports.contains(&port),
        None => port == default_port,
    }
}

fn address_matches(entries: &[String], ip: IpAddr) -> bool {
    entries.iter().any(|raw| {
        let raw = raw.trim();
        if let Ok(net) = raw.parse::<IpNet>() {
            return net.contains(&ip);
        }
        raw.parse::<IpAddr>().is_ok_and(|address| address == ip)
    })
}

fn domain_matches(pattern: &str, host: &str) -> bool {
    crate::dns_plan::domain_matches(pattern, host)
}

fn normalize_host(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_end_matches('.');
    if raw.is_empty() || raw.len() > 253 {
        return None;
    }
    let host = raw.to_ascii_lowercase();
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    if !host
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(host)
}

fn sniff_tls(prefix: &[u8]) -> SniffOutcome {
    if prefix.is_empty() {
        return SniffOutcome::need_more();
    }
    if prefix[0] != 0x16 {
        return SniffOutcome::none();
    }
    let mut handshake = Vec::new();
    let mut body_len = None;
    let mut offset = 0usize;
    loop {
        if prefix.len() < offset + 5 {
            return SniffOutcome::need_more();
        }
        if prefix[offset] != 0x16 {
            return SniffOutcome::none();
        }
        if prefix[offset + 1] != 0x03 {
            return SniffOutcome::none();
        }
        let record_len = u16::from_be_bytes([prefix[offset + 3], prefix[offset + 4]]) as usize;
        if prefix.len() < offset + 5 + record_len {
            return SniffOutcome::need_more();
        }
        let record = &prefix[offset + 5..offset + 5 + record_len];
        handshake.extend_from_slice(record);
        offset += 5 + record_len;
        if body_len.is_none() && handshake.len() >= 4 {
            if handshake[0] != 0x01 {
                return SniffOutcome::none();
            }
            body_len =
                Some(u32::from_be_bytes([0, handshake[1], handshake[2], handshake[3]]) as usize);
        }
        if let Some(len) = body_len
            && handshake.len() >= 4 + len
        {
            break;
        }
        if offset >= prefix.len() {
            return SniffOutcome::need_more();
        }
    }
    let body_len = body_len.unwrap_or_default();
    let body = &handshake[4..4 + body_len];
    if body.len() <= 34 {
        return SniffOutcome::none();
    }
    let mut offset = 34;
    let session_len = body[offset] as usize;
    offset += 1 + session_len;
    if offset + 2 > body.len() {
        return SniffOutcome::none();
    }
    let cipher_len = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    offset += 2 + cipher_len;
    if offset >= body.len() {
        return SniffOutcome::none();
    }
    let compression_len = body[offset] as usize;
    offset += 1 + compression_len;
    if offset + 2 > body.len() {
        return SniffOutcome::none();
    }
    let extensions_len = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    offset += 2;
    let end = (offset + extensions_len).min(body.len());
    while offset + 4 <= end {
        let kind = u16::from_be_bytes([body[offset], body[offset + 1]]);
        let len = u16::from_be_bytes([body[offset + 2], body[offset + 3]]) as usize;
        offset += 4;
        if offset + len > end {
            return SniffOutcome::none();
        }
        if kind == 0xfe0d {
            // Encrypted ClientHello hides SNI; never guess.
            return SniffOutcome::none();
        }
        if kind == 0x0000 {
            let data = &body[offset..offset + len];
            if data.len() < 2 {
                return SniffOutcome::none();
            }
            let list_len = u16::from_be_bytes([data[0], data[1]]) as usize;
            let mut pos = 2;
            let list_end = (2 + list_len).min(data.len());
            while pos + 3 <= list_end {
                let name_type = data[pos];
                let name_len = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
                pos += 3;
                if pos + name_len > list_end {
                    break;
                }
                if name_type == 0
                    && let Ok(name) = std::str::from_utf8(&data[pos..pos + name_len])
                    && let Some(host) = normalize_host(name)
                {
                    return SniffOutcome::found(host, "tls");
                }
                pos += name_len;
            }
        }
        offset += len;
    }
    SniffOutcome::none()
}

fn sniff_http(prefix: &[u8]) -> SniffOutcome {
    if prefix.starts_with(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n") {
        return sniff_http2(&prefix[24..]);
    }
    if prefix.len() < 24 && b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".starts_with(prefix) {
        return SniffOutcome::need_more();
    }
    let Some(space) = prefix.iter().position(|byte| *byte == b' ') else {
        return if prefix.len() < 16 {
            SniffOutcome::need_more()
        } else {
            SniffOutcome::none()
        };
    };
    let method = &prefix[..space];
    if method.is_empty() || !method.iter().all(|byte| byte.is_ascii_uppercase()) {
        return SniffOutcome::none();
    }
    let rest = &prefix[space + 1..];
    let Some(target_end) = rest.iter().position(|byte| *byte == b' ') else {
        return SniffOutcome::need_more();
    };
    let target = &rest[..target_end];
    if target.starts_with(b"http://") || target.starts_with(b"https://") {
        if let Ok(text) = std::str::from_utf8(target)
            && let Some(authority) = text
                .split_once("://")
                .map(|(_, rest)| rest)
                .and_then(|rest| rest.split('/').next())
            && let Some(host) = parse_authority(authority)
        {
            return SniffOutcome::found(host, "http");
        }
        return SniffOutcome::none();
    }
    let Some(headers_end) = find_crlfcrlf(prefix) else {
        return SniffOutcome::need_more();
    };
    let header_text = match std::str::from_utf8(&prefix[..headers_end]) {
        Ok(text) => text,
        Err(_) => return SniffOutcome::none(),
    };
    for line in header_text.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("host")
            && let Some(host) = parse_authority(value.trim())
        {
            return SniffOutcome::found(host, "http");
        }
    }
    SniffOutcome::none()
}

fn find_crlfcrlf(data: &[u8]) -> Option<usize> {
    data.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 2)
}

fn parse_authority(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let host = if let Some(rest) = raw.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        raw.split(':').next()?
    };
    normalize_host(host)
}

fn sniff_http2(data: &[u8]) -> SniffOutcome {
    let mut offset = 0;
    let mut header_block: Vec<u8> = Vec::new();
    let mut collecting = false;
    while offset + 9 <= data.len() {
        let len = ((data[offset] as usize) << 16)
            | ((data[offset + 1] as usize) << 8)
            | data[offset + 2] as usize;
        let frame_type = data[offset + 3];
        let flags = data[offset + 4];
        if offset + 9 + len > data.len() {
            return SniffOutcome::need_more();
        }
        let payload = &data[offset + 9..offset + 9 + len];
        offset += 9 + len;
        match frame_type {
            0x01 => {
                // HEADERS: skip optional padding and priority.
                let mut start = 0;
                let mut end = payload.len();
                if flags & 0x08 != 0 && !payload.is_empty() {
                    start = 1;
                    end = end.saturating_sub(payload[0] as usize);
                }
                if flags & 0x20 != 0 {
                    start += 5;
                }
                if start >= end {
                    return SniffOutcome::none();
                }
                header_block.extend_from_slice(&payload[start..end]);
                collecting = true;
                if flags & 0x04 != 0 {
                    return sniff_hpack_authority(&header_block);
                }
            }
            0x09 if collecting => {
                header_block.extend_from_slice(payload);
                if flags & 0x04 != 0 {
                    return sniff_hpack_authority(&header_block);
                }
            }
            0x04 | 0x08 | 0x06 | 0x03 => {}
            _ => {
                if collecting {
                    return SniffOutcome::none();
                }
            }
        }
        if offset == data.len() && collecting {
            return SniffOutcome::need_more();
        }
    }
    SniffOutcome::need_more()
}

fn sniff_hpack_authority(block: &[u8]) -> SniffOutcome {
    let mut offset = 0;
    while offset < block.len() {
        let first = block[offset];
        if first & 0x80 != 0 {
            let Some(index) = read_prefixed_int(block, &mut offset, 7) else {
                return SniffOutcome::none();
            };
            if index == 1 || index == 38 {
                // Static `:authority`/`host` entries carry empty values.
                return SniffOutcome::none();
            }
            continue;
        }
        if first & 0x20 != 0 {
            if read_prefixed_int(block, &mut offset, 5).is_none() {
                return SniffOutcome::none();
            }
            continue;
        }
        let prefix = if first & 0x40 != 0 { 6 } else { 4 };
        let name_index = match read_prefixed_int(block, &mut offset, prefix) {
            Some(index) => index,
            None => return SniffOutcome::none(),
        };
        let name = if name_index == 0 {
            match read_hpack_string(block, &mut offset) {
                Some(name) => String::from_utf8_lossy(&name).to_ascii_lowercase(),
                None => return SniffOutcome::none(),
            }
        } else {
            static_name(name_index).unwrap_or_default().to_owned()
        };
        let Some(value) = read_hpack_string(block, &mut offset) else {
            return SniffOutcome::none();
        };
        if name == ":authority" || name == "host" {
            let text = String::from_utf8_lossy(&value);
            if let Some(host) = parse_authority(&text) {
                return SniffOutcome::found(host, "http2");
            }
        }
    }
    SniffOutcome::none()
}

fn read_prefixed_int(data: &[u8], offset: &mut usize, prefix: u8) -> Option<usize> {
    let first = *data.get(*offset)?;
    *offset += 1;
    let mask = (1u8 << prefix) - 1;
    let mut value = (first & mask) as usize;
    if value < mask as usize {
        return Some(value);
    }
    let mut shift = 0;
    loop {
        let byte = *data.get(*offset)?;
        *offset += 1;
        value = value.checked_add(((byte & 0x7f) as usize) << shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 28 {
            return None;
        }
    }
}

fn read_hpack_string(data: &[u8], offset: &mut usize) -> Option<Vec<u8>> {
    let first = *data.get(*offset)?;
    let huffman = first & 0x80 != 0;
    let len = read_prefixed_int(data, offset, 7)?;
    let bytes = data.get(*offset..*offset + len)?.to_vec();
    *offset += len;
    if huffman {
        return crate::hpack_huffman::decode(&bytes);
    }
    Some(bytes)
}

fn static_name(index: usize) -> Option<&'static str> {
    const NAMES: [&str; 62] = [
        "",
        ":authority",
        ":method",
        ":method",
        ":path",
        ":path",
        ":scheme",
        ":scheme",
        ":status",
        ":status",
        ":status",
        ":status",
        ":status",
        ":status",
        ":status",
        "accept-charset",
        "accept-encoding",
        "accept-language",
        "accept-ranges",
        "accept",
        "access-control-allow-origin",
        "age",
        "allow",
        "authorization",
        "cache-control",
        "content-disposition",
        "content-encoding",
        "content-language",
        "content-length",
        "content-location",
        "content-range",
        "content-type",
        "cookie",
        "date",
        "etag",
        "expect",
        "expires",
        "from",
        "host",
        "if-match",
        "if-modified-since",
        "if-none-match",
        "if-range",
        "if-unmodified-since",
        "last-modified",
        "link",
        "location",
        "max-forwards",
        "proxy-authenticate",
        "proxy-authorization",
        "range",
        "referer",
        "refresh",
        "retry-after",
        "server",
        "set-cookie",
        "strict-transport-security",
        "transfer-encoding",
        "user-agent",
        "vary",
        "via",
        "www-authenticate",
    ];
    NAMES.get(index).copied().filter(|name| !name.is_empty())
}

pub(crate) type SniffedHost = (String, bool, Option<&'static str>);

pub(crate) fn sniff_failure_key(
    domain: Option<&str>,
    dest_ip: Option<IpAddr>,
    fallback_host: &str,
) -> String {
    domain
        .map(str::to_owned)
        .or_else(|| dest_ip.map(|ip| ip.to_string()))
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| fallback_host.to_owned())
}

pub(crate) enum SniffReadOutcome {
    Ready(Vec<u8>, Option<SniffedHost>),
    Closed,
    ReadError(std::io::Error),
}

/// Read side shared by TUN and local proxy sniffing.
pub(crate) trait SniffIo {
    async fn sniff_read(&mut self, buf: &mut [u8]) -> std::io::Result<usize>;
}

impl SniffIo for TcpStream {
    async fn sniff_read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        AsyncReadExt::read(self, buf).await
    }
}

impl SniffIo for crate::netstack::StackStream {
    async fn sniff_read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        crate::netstack::StackStream::read(self, buf).await
    }
}

/// Reads the bounded prefix needed for protocol sniffing. A slow client keeps its tunnel:
/// timeout stops sniffing without recording a protocol failure. Closed and read errors are
/// returned separately so TUN can propagate the original I/O error.
pub(crate) async fn sniff_stream_prefix<S: SniffIo>(
    stream: &mut S,
    resolver: &Resolver,
    port: u16,
    dest_ip: Option<IpAddr>,
    domain: Option<&str>,
    key_fallback: &str,
    mut prefix: Vec<u8>,
) -> SniffReadOutcome {
    let key = sniff_failure_key(domain, dest_ip, key_fallback);
    let mut buffer = [0u8; 4096];
    loop {
        let outcome = resolver.sniff_prefix(port, &prefix);
        if let Some(host) = outcome.domain {
            if resolver.sniff_skip_domain(&host) {
                return SniffReadOutcome::Ready(prefix, None);
            }
            let source = outcome.source.unwrap_or("");
            let override_dest = resolver.sniff_should_override(
                domain,
                dest_ip.is_some(),
                Some((host.as_str(), source)),
            );
            return SniffReadOutcome::Ready(prefix, Some((host, override_dest, outcome.source)));
        }
        if outcome.need_more && prefix.len() < resolver.sniff_buffer_bytes() {
            let remaining = resolver.sniff_buffer_bytes() - prefix.len();
            let limit = remaining.min(buffer.len());
            match tokio::time::timeout(SNIFF_READ_TIMEOUT, stream.sniff_read(&mut buffer[..limit]))
                .await
            {
                Ok(Ok(0)) => return SniffReadOutcome::Closed,
                Ok(Ok(read)) => {
                    prefix.extend_from_slice(&buffer[..read]);
                    continue;
                }
                Ok(Err(error)) => return SniffReadOutcome::ReadError(error),
                Err(_) => return SniffReadOutcome::Ready(prefix, None),
            }
        }
        resolver.record_sniff_failure(&key);
        return SniffReadOutcome::Ready(prefix, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http1_host_and_absolute_uri() {
        let request = b"GET / HTTP/1.1\r\nHost: Example.COM:8080\r\n\r\n";
        assert_eq!(sniff_http(request).domain.as_deref(), Some("example.com"));
        let absolute = b"GET http://cdn.example.net/a HTTP/1.1\r\nHost: other\r\n\r\n";
        assert_eq!(
            sniff_http(absolute).domain.as_deref(),
            Some("cdn.example.net")
        );
    }

    struct Flood {
        remaining: usize,
    }

    impl SniffIo for Flood {
        async fn sniff_read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let read = buf.len().min(self.remaining);
            buf[..read].fill(0);
            self.remaining -= read;
            Ok(read)
        }
    }

    #[tokio::test]
    async fn sniff_prefix_never_exceeds_profile_buffer() {
        use crate::config::{DiagnosticsConfig, DnsConfig, SnifferConfig, SnifferProtocol};
        use crate::dns::Resolver;
        use crate::profile::ResourceProfile;

        let mut sniffer = SnifferConfig {
            enable: true,
            ..Default::default()
        };
        sniffer.sniff.tls = SnifferProtocol {
            ports: Some(vec![443]),
            ..Default::default()
        };
        let resolver = Resolver::with_config(
            &DnsConfig::default(),
            &std::collections::BTreeMap::new(),
            &sniffer,
            &DiagnosticsConfig::default(),
            ResourceProfile::Hard,
        );
        let budget = resolver.sniff_buffer_bytes();
        let mut prefix = vec![0u8; 4095];
        prefix[..5].copy_from_slice(&[0x16, 0x03, 0x03, 0xff, 0xff]);
        let mut stream = Flood { remaining: 1 << 20 };
        let outcome =
            sniff_stream_prefix(&mut stream, &resolver, 443, None, None, "", prefix).await;
        let SniffReadOutcome::Ready(prefix, None) = outcome else {
            panic!("expected budget stop");
        };
        assert_eq!(prefix.len(), budget);
    }

    fn tls_handshake(sni: &str) -> Vec<u8> {
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[0u8; 32]);
        body.push(0); // session id
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&[0x13, 0x01]);
        body.push(1);
        body.push(0);
        let sni = sni.as_bytes();
        let mut ext = Vec::new();
        ext.extend_from_slice(&0u16.to_be_bytes());
        ext.extend_from_slice(&((sni.len() + 5) as u16).to_be_bytes());
        ext.extend_from_slice(&((sni.len() + 3) as u16).to_be_bytes());
        ext.push(0);
        ext.extend_from_slice(&(sni.len() as u16).to_be_bytes());
        ext.extend_from_slice(sni);
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);
        let mut handshake = vec![0x01, 0, 0, 0];
        let len = body.len() as u32;
        handshake[1..4].copy_from_slice(&len.to_be_bytes()[1..4]);
        handshake.extend_from_slice(&body);
        handshake
    }

    #[test]
    fn parses_tls_client_hello_sni() {
        let handshake = tls_handshake("api.example.com");
        let mut hello = vec![0x16, 0x03, 0x01];
        hello.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
        hello.extend_from_slice(&handshake);
        let outcome = sniff_tls(&hello);
        assert_eq!(outcome.domain.as_deref(), Some("api.example.com"));
        assert_eq!(outcome.source, Some("tls"));
    }

    #[test]
    fn parses_tls_client_hello_split_across_records() {
        let mut hello = vec![0x16, 0x03, 0x01];
        let handshake = tls_handshake("split.example.com");
        let first = handshake[..12].to_vec();
        let second = handshake[12..].to_vec();
        hello.extend_from_slice(&(first.len() as u16).to_be_bytes());
        hello.extend_from_slice(&first);
        hello.extend_from_slice(&[0x16, 0x03, 0x01]);
        hello.extend_from_slice(&(second.len() as u16).to_be_bytes());
        hello.extend_from_slice(&second);
        let outcome = sniff_tls(&hello);
        assert_eq!(outcome.domain.as_deref(), Some("split.example.com"));
        assert_eq!(outcome.source, Some("tls"));
    }

    #[test]
    fn rejects_truncated_tls_client_hello_without_panicking() {
        let mut hello = vec![0x16, 0x03, 0x01, 0x00, 0x26, 0x01, 0x00, 0x00, 0x22];
        hello.extend_from_slice(&[0u8; 34]);
        let outcome = sniff_tls(&hello);
        assert!(outcome.domain.is_none());
        assert!(!outcome.need_more);
    }

    fn http2_request(header_block: &[u8]) -> Vec<u8> {
        let mut data = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        let len = header_block.len() as u32;
        data.extend_from_slice(&len.to_be_bytes()[1..]);
        data.push(0x01);
        data.push(0x04);
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(header_block);
        data
    }

    #[test]
    fn parses_http2_authority_literal_and_huffman() {
        let literal = b"allowed.example";
        let mut block = vec![0x01, literal.len() as u8];
        block.extend_from_slice(literal);
        let outcome = sniff_http(&http2_request(&block));
        assert_eq!(outcome.domain.as_deref(), Some("allowed.example"));
        assert_eq!(outcome.source, Some("http2"));

        let encoded = [
            0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
        ];
        let mut huffman = vec![0x01, 0x80 | encoded.len() as u8];
        huffman.extend_from_slice(&encoded);
        let outcome = sniff_http(&http2_request(&huffman));
        assert_eq!(outcome.domain.as_deref(), Some("www.example.com"));
    }

    #[test]
    fn failure_cache_skips_after_threshold_and_force_domain_is_exempt() {
        let mut config = SnifferConfig {
            enable: true,
            ..SnifferConfig::default()
        };
        config.force_domain = vec!["force.example".into()];
        let sniffer = Sniffer::new(config, crate::profile::ResourceProfile::Soft);
        assert!(!sniffer.failure_skipped("skip.example"));
        for _ in 0..5 {
            sniffer.record_failure("skip.example");
            assert!(!sniffer.failure_skipped("skip.example"));
        }
        sniffer.record_failure("skip.example");
        assert!(sniffer.failure_skipped("skip.example"));
        for _ in 0..10 {
            sniffer.record_failure("force.example");
        }
        assert!(!sniffer.failure_skipped("force.example"));
    }

    #[test]
    fn override_and_skip_rules_follow_config() {
        let mut config = SnifferConfig {
            enable: true,
            override_destination: false,
            parse_pure_ip: false,
            force_dns_mapping: false,
            ..SnifferConfig::default()
        };
        config.force_domain = vec!["forced.example".into()];
        config.sniff.tls.ports = Some(vec![443]);
        config.sniff.http.ports = Some(vec![80]);
        config.skip_src_address = vec!["192.0.2.1".into()];
        config.skip_dst_address = vec!["198.51.100.0/24".into()];
        let sniffer = Sniffer::new(config, crate::profile::ResourceProfile::Soft);
        assert!(!sniffer.should_override(None, true, None));
        assert!(!sniffer.should_override(Some("plain.example"), true, None));
        assert!(sniffer.should_override(Some("forced.example"), true, None));
        assert!(sniffer.should_sniff(None, None, 443));
        assert!(!sniffer.should_sniff(None, None, 8443));
        assert!(!sniffer.should_sniff(Some("192.0.2.1".parse().unwrap()), None, 443));
        assert!(!sniffer.should_sniff(None, Some("198.51.100.7".parse().unwrap()), 443));

        let mut mapping = SnifferConfig {
            enable: true,
            override_destination: false,
            parse_pure_ip: false,
            force_dns_mapping: true,
            ..SnifferConfig::default()
        };
        mapping.force_domain.clear();
        let sniffer = Sniffer::new(mapping, crate::profile::ResourceProfile::Soft);
        assert!(sniffer.should_override(Some("mapped.example"), true, None));

        let mut protocol = SnifferConfig {
            enable: true,
            override_destination: true,
            force_dns_mapping: false,
            ..SnifferConfig::default()
        };
        protocol.sniff.tls.override_destination = Some(false);
        protocol.force_domain = vec!["forced-sniff.example".into()];
        let sniffer = Sniffer::new(protocol, crate::profile::ResourceProfile::Soft);
        assert!(!sniffer.should_override(
            Some("plain.example"),
            true,
            Some(("plain.example", "tls")),
        ));
        assert!(sniffer.should_override(
            Some("plain.example"),
            true,
            Some(("plain.example", "http")),
        ));
        assert!(sniffer.should_override(None, true, Some(("forced-sniff.example", "tls")),));
    }

    #[test]
    fn pure_ip_sniff_respects_override_destination() {
        let mut config = SnifferConfig {
            enable: true,
            override_destination: false,
            parse_pure_ip: true,
            ..SnifferConfig::default()
        };
        let sniffer = Sniffer::new(config.clone(), crate::profile::ResourceProfile::Soft);
        assert!(!sniffer.should_override(None, true, Some(("pure.example", "tls")),));
        assert!(!sniffer.should_override(None, true, Some(("pure.example", "http")),));
        config.sniff.tls.override_destination = Some(true);
        let sniffer = Sniffer::new(config, crate::profile::ResourceProfile::Soft);
        assert!(sniffer.should_override(None, true, Some(("pure.example", "tls")),));
        assert!(!sniffer.should_override(None, true, Some(("pure.example", "http")),));
    }
}
