//! Local DNS responder (ADR 0049). Bounded cache, mode-aware upstream TCP path, and a
//! bounded IP-to-domain association for routing rules.

use crate::dispatch::Dispatcher;
use crate::domain_association::DomainAssociation;
use crate::profile::ResourceProfile;
use lru::LruCache;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use xp_transport::{InterfaceSocketProtector, SocketProtector, Target};

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_OPT: u16 = 41;
const TYPE_SVCB: u16 = 64;
const TYPE_HTTPS: u16 = 65;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const BOOTSTRAP_UDP_TIMEOUT: Duration = Duration::from_millis(1_500);
const BOOTSTRAP_TCP_TIMEOUT: Duration = Duration::from_millis(2_500);
const ALIDNS_BOOTSTRAP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)), 53);
const DNSPOD_BOOTSTRAP: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(119, 29, 29, 29)), 53);
/// Floor of a stored lifetime. It is 1 s rather than a comfort value: a record with TTL 0 is
/// not cached at all, and any larger floor would serve a failover or DDNS record past the
/// lifetime its authority asked for.
const MIN_TTL: u32 = 1;
const MAX_TTL: u32 = 3600;
/// Per-entry cap on cached addresses: a TCP answer can carry thousands of records, and an
/// unauthenticated LAN peer chooses which names fill the cache.
const MAX_CACHED_ADDRESSES: usize = 64;
const MAX_NAME_STEPS: usize = 128;
/// Largest UDP answer this responder sends; a bigger one is truncated with TC set so the
/// client retries over TCP instead of waiting for a datagram the stack cannot carry.
pub(crate) const UDP_LIMIT: usize = 1232;

/// Largest answer the stream transport carries. A TCP reply is framed by a 16-bit length, so
/// this is the framing bound rather than a statement about the client's receive buffer.
pub(crate) const STREAM_LIMIT: usize = u16::MAX as usize;

const CLASS_IN: u16 = 1;

/// Wire size of the OPT pseudo-record this responder appends: root name, type, advertised
/// payload, extended rcode and version, then an empty RDATA length.
const OPT_RECORD_LEN: usize = 11;

/// RFC 6891 requires the responder to carry an OPT record whenever the query had one; the
/// answer would otherwise look like a plain DNS answer to an EDNS0 client.
fn push_opt(out: &mut Vec<u8>) {
    out.push(0);
    out.extend_from_slice(&TYPE_OPT.to_be_bytes());
    out.extend_from_slice(&(UDP_LIMIT as u16).to_be_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&0u16.to_be_bytes());
}

/// Answer cache and upstream client.
pub struct Resolver {
    upstream: SocketAddr,
    cache: Mutex<LruCache<(String, u16), CacheEntry>>,
    domains: DomainAssociation,
    inflight: Mutex<HashMap<(String, u16), Arc<Notify>>>,
    generation: AtomicU64,
}

struct CacheEntry {
    addresses: Vec<IpAddr>,
    expires: Instant,
}

/// Retires one in-flight group on drop, so a cancelled or panicking leader cannot leave its
/// key wedged: every later query for that name would wait on a notifier nobody owns.
struct InflightGuard<'a> {
    inflight: &'a Mutex<HashMap<(String, u16), Arc<Notify>>>,
    key: &'a (String, u16),
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if let Some(notify) = self.inflight.lock().expect("inflight").remove(self.key) {
            notify.notify_waiters();
        }
    }
}

/// One parsed question, plus the offsets needed to echo it.
struct Query {
    id: u16,
    rd: bool,
    name: String,
    qtype: u16,
    qclass: u16,
    question_end: usize,
    /// UDP payload size the client advertised with an `OPT` record; it is the only statement
    /// of how large an answer that client can receive.
    edns: Option<u16>,
}

impl Resolver {
    pub fn new(upstream: SocketAddr, cache_capacity: usize) -> Self {
        Self::with_profile(upstream, cache_capacity, ResourceProfile::Soft)
    }

    /// Builds a resolver whose domain-association table follows the active profile.
    pub fn with_profile(
        upstream: SocketAddr,
        cache_capacity: usize,
        profile: ResourceProfile,
    ) -> Self {
        let capacity = NonZeroUsize::new(cache_capacity.max(16)).expect("capacity is non-zero");
        Self {
            upstream,
            cache: Mutex::new(LruCache::new(capacity)),
            domains: DomainAssociation::new(profile.domain_entries()),
            inflight: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
        }
    }

    /// Drops every cached answer. Called when the tunnel is rebuilt, so a name is not
    /// answered with what the previous endpoint saw.
    pub fn clear(&self) {
        // A fetch that started before the rebuild must not repopulate the cache with what
        // the previous endpoint saw.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.cache.lock().expect("cache").clear();
        self.domains.clear();
    }

    /// Drops cached DNS answers while keeping live IP-to-domain associations intact.
    pub fn clear_cache(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.cache.lock().expect("cache").clear();
    }

    #[cfg(test)]
    pub(crate) fn cache_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn seed_test_record(&self, name: &str, ip: IpAddr) {
        let folded = name.trim_end_matches('.').to_ascii_lowercase();
        let qtype = if ip.is_ipv6() { TYPE_AAAA } else { TYPE_A };
        self.cache.lock().expect("cache").put(
            (folded, qtype),
            CacheEntry {
                addresses: vec![ip],
                expires: Instant::now() + Duration::from_secs(60),
            },
        );
    }

    pub fn domain_for(&self, address: IpAddr) -> Option<String> {
        self.domains.lookup(address)
    }

    pub fn upstream_addr(&self) -> SocketAddr {
        self.upstream
    }

    /// Resolves `name` via this resolver's cache and controlled upstream (`dns_route()`).
    pub async fn resolve_ip(&self, name: &str, dispatcher: &Dispatcher) -> Option<IpAddr> {
        let folded = name.trim_end_matches('.').to_ascii_lowercase();
        if folded.is_empty() {
            return None;
        }
        for qtype in [TYPE_A, TYPE_AAAA] {
            if let Some((addresses, _)) = self.lookup(&folded, qtype)
                && let Some(first) = addresses.first().copied()
            {
                return Some(first);
            }
        }
        for qtype in [TYPE_A, TYPE_AAAA] {
            let query = build_query(next_query_id(), &folded, qtype)?;
            let response = self.answer(&query, dispatcher, STREAM_LIMIT).await?;
            if let Some((addresses, _)) = parse_answers(&response, qtype)
                && let Some(first) = addresses.first().copied()
            {
                return Some(first);
            }
        }
        None
    }

    /// Answers from the cache alone, without taking an upstream permit.
    ///
    /// A cache hit must not wait behind an upstream fetch that can hold a permit for seconds:
    /// the whole point of the cache is to answer while the tunnel is busy. `None` means the
    /// slow path has to run.
    pub fn cached(&self, query: &[u8], limit: usize) -> Option<Vec<u8>> {
        let parsed = parse_query(query)?;
        if parsed.qclass != CLASS_IN {
            return Some(build_error(query, &parsed, 4));
        }
        if parsed.qtype == TYPE_SVCB || parsed.qtype == TYPE_HTTPS {
            return Some(build_response(query, &parsed, &[], 60, limit));
        }
        if parsed.qtype != TYPE_A && parsed.qtype != TYPE_AAAA {
            return None;
        }
        let (addresses, ttl) = self.lookup(&parsed.name, parsed.qtype)?;
        Some(build_response(query, &parsed, &addresses, ttl, limit))
    }

    /// Answers one datagram. Returns `None` only for messages that are not standard queries.
    pub async fn answer(
        &self,
        query: &[u8],
        dispatcher: &Dispatcher,
        limit: usize,
    ) -> Option<Vec<u8>> {
        let parsed = parse_query(query)?;
        // The forward path sizes its own datagram from this value, so the bound is resolved
        // here as well as inside `build_response`, which must hold on its own.
        let limit = effective_limit(limit, &parsed);
        if parsed.qclass != CLASS_IN {
            // Answering a non-IN class from the IN cache would hand back a record the
            // client never asked for.
            return Some(build_error(query, &parsed, 4));
        }
        if parsed.qtype == TYPE_SVCB || parsed.qtype == TYPE_HTTPS {
            return Some(build_response(query, &parsed, &[], 60, limit));
        }
        if parsed.qtype != TYPE_A && parsed.qtype != TYPE_AAAA {
            return Some(self.forward(query, &parsed, dispatcher, limit).await);
        }
        let key = (parsed.name.clone(), parsed.qtype);
        // Every round either answers from the cache, becomes the leader, or waits for a
        // leader that always wakes its waiters — so this loop terminates.
        loop {
            if let Some((addresses, ttl)) = self.lookup(&parsed.name, parsed.qtype) {
                return Some(build_response(query, &parsed, &addresses, ttl, limit));
            }
            let leader = {
                let mut inflight = self.inflight.lock().expect("inflight");
                match inflight.get(&key) {
                    Some(existing) => Some(existing.clone()),
                    None => {
                        inflight.insert(key.clone(), Arc::new(Notify::new()));
                        None
                    }
                }
            };
            let Some(notify) = leader else {
                // A leader whose future is dropped (the TCP path has an outer deadline) or
                // that panics still retires its entry and wakes its waiters; otherwise the
                // key stays wedged for the process lifetime.
                let _leader = InflightGuard {
                    inflight: &self.inflight,
                    key: &key,
                };
                let response = self.fetch(query, &parsed, dispatcher, limit).await;
                return Some(response);
            };
            // Register while the map is locked: the leader retires its entry under the same
            // lock, so either this task is armed before `notify_waiters`, or the entry is
            // already gone and it re-elects instead of sleeping on a notifier nobody owns.
            let notified = notify.notified();
            tokio::pin!(notified);
            let still_pending = {
                let inflight = self.inflight.lock().expect("inflight");
                notified.as_mut().enable();
                inflight
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &notify))
            };
            if !still_pending {
                continue;
            }
            if let Some((addresses, ttl)) = self.lookup(&parsed.name, parsed.qtype) {
                return Some(build_response(query, &parsed, &addresses, ttl, limit));
            }
            notified.await;
        }
    }

    /// Returns the cached addresses and the TTL they have left.
    fn lookup(&self, name: &str, qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
        let now = Instant::now();
        let key = (name.to_owned(), qtype);
        let mut cache = self.cache.lock().expect("cache");
        let expired = {
            match cache.get(&key) {
                // A hit promotes the entry to most-recently-used, which is what keeps a hot
                // name resident while one-off lookups age out at capacity.
                Some(entry) if entry.expires > now => {
                    // Advertising the full TTL again or flooring a short remainder would both
                    // outlive the record on the client side, so a near-expiry hit reports
                    // exactly what is left.
                    let left = u32::try_from(entry.expires.duration_since(now).as_secs())
                        .unwrap_or(MAX_TTL);
                    return Some((entry.addresses.clone(), left.min(MAX_TTL)));
                }
                Some(_) => true,
                None => return None,
            }
        };
        if expired {
            cache.pop(&key);
        }
        None
    }

    fn store(&self, name: &str, qtype: u16, addresses: Vec<IpAddr>, ttl: u32) {
        let mut addresses = addresses;
        addresses.truncate(MAX_CACHED_ADDRESSES);
        // TTL 0 means "do not cache": the upstream is forcing a re-resolution. The answer
        // still carries IP-to-domain association for routing, with the minimum bounded TTL.
        let cacheable = ttl != 0;
        let ttl = ttl.clamp(MIN_TTL, MAX_TTL);
        let expires = Instant::now() + Duration::from_secs(u64::from(ttl));
        self.domains.record(name, &addresses, expires);
        if !cacheable {
            return;
        }
        let mut cache = self.cache.lock().expect("cache");
        if cache.len() >= cache.cap().get() {
            let now = Instant::now();
            let expired: Vec<_> = cache
                .iter()
                .filter(|(_, entry)| entry.expires <= now)
                .map(|(key, _)| key.clone())
                .collect();
            for key in expired {
                cache.pop(&key);
            }
        }
        // `put` evicts the least-recently-used entry once the capacity is reached, so a hot
        // name survives a stream of one-off lookups instead of being dropped at random.
        cache.put((name.to_owned(), qtype), CacheEntry { addresses, expires });
    }

    async fn fetch(
        &self,
        query: &[u8],
        parsed: &Query,
        dispatcher: &Dispatcher,
        limit: usize,
    ) -> Vec<u8> {
        let generation = self.generation.load(Ordering::SeqCst);
        let upstream = tokio::time::timeout(UPSTREAM_TIMEOUT, self.upstream(query, dispatcher))
            .await
            .ok()
            .and_then(Result::ok);
        let Some(mut response) = upstream else {
            return build_error(query, parsed, 2);
        };
        if !answers_the_question(query, parsed, &response) {
            return build_error(query, parsed, 2);
        }
        if let Some((addresses, ttl)) = parse_answers(&response, parsed.qtype) {
            if self.generation.load(Ordering::SeqCst) == generation {
                self.store(&parsed.name, parsed.qtype, addresses, ttl);
            }
            if response.len() <= limit {
                rewrite_answer_ttls(&mut response, ttl);
            }
        }
        if response.len() > limit {
            // Over the reply transport's ceiling the fresh answer is rebuilt from the record
            // just cached, so TC is set instead of sending a datagram the client discards.
            let rcode = response.get(3).map_or(0, |byte| byte & 0x0F);
            return match self.lookup(&parsed.name, parsed.qtype) {
                Some((addresses, ttl)) => build_response(query, parsed, &addresses, ttl, limit),
                None => build_truncated(query, parsed, rcode),
            };
        }
        response
    }

    async fn forward(
        &self,
        query: &[u8],
        parsed: &Query,
        dispatcher: &Dispatcher,
        limit: usize,
    ) -> Vec<u8> {
        let upstream = tokio::time::timeout(UPSTREAM_TIMEOUT, self.upstream(query, dispatcher))
            .await
            .ok()
            .and_then(Result::ok);
        match upstream {
            // A relayed answer that does not fit one datagram is truncated, not dropped.
            Some(response) if answers_the_question(query, parsed, &response) => {
                if response.len() <= limit {
                    response
                } else {
                    let rcode = response.get(3).map_or(0, |byte| byte & 0x0F);
                    build_truncated(query, parsed, rcode)
                }
            }
            _ => build_error(query, parsed, 2),
        }
    }

    async fn upstream(&self, query: &[u8], dispatcher: &Dispatcher) -> io::Result<Vec<u8>> {
        let target = Target::new(self.upstream.ip().to_string(), self.upstream.port());
        let mut flow = dispatcher.connect_dns(&target).await?;
        let len = u16::try_from(query.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "query too long"))?
            .to_be_bytes();
        flow.write_all(&len).await?;
        flow.write_all(query).await?;
        let mut len_buf = [0u8; 2];
        flow.read_exact(&mut len_buf).await?;
        let size = usize::from(u16::from_be_bytes(len_buf));
        if size < 12 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short dns response",
            ));
        }
        let mut response = vec![0u8; size];
        flow.read_exact(&mut response).await?;
        let _ = flow.shutdown().await;
        Ok(response)
    }
}

/// Resolves `name` without the system resolver.
///
/// The router's own resolver points back at this client, so a bootstrapping lookup
/// through `getaddrinfo` would close a loop on itself. Queries go straight to
/// `upstream` in plaintext and leave through `bind_iface` when configured.
pub async fn resolve_host(
    name: &str,
    upstream: SocketAddr,
    bind_iface: Option<&str>,
) -> io::Result<Vec<IpAddr>> {
    let protector = match bind_iface {
        Some(iface) => Some(InterfaceSocketProtector::new(iface)?),
        None => None,
    };
    let protector = protector.as_ref().map(|item| item as &dyn SocketProtector);
    resolve_host_protected(name, upstream, protector).await
}

/// Resolves `name` over plaintext UDP protected by `protector` before sending.
pub async fn resolve_host_protected(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<Vec<IpAddr>> {
    // Ask both families at once, but return as soon as A yields an address so a stalled AAAA
    // lookup cannot add multi-second timeouts on IPv4-capable networks. Never let an early AAAA
    // skip a still-pending A lookup on IPv4-only hosts.
    let a_fut = probe(name, upstream, protector, TYPE_A);
    let aaaa_fut = probe(name, upstream, protector, TYPE_AAAA);
    tokio::pin!(a_fut, aaaa_fut);
    let mut aaaa_result: Option<io::Result<Vec<IpAddr>>> = None;
    let a_result = loop {
        tokio::select! {
            res = &mut a_fut => break res,
            res = &mut aaaa_fut, if aaaa_result.is_none() => {
                aaaa_result = Some(res);
            }
        }
    };
    if let Ok(addresses) = a_result
        && !addresses.is_empty()
    {
        return Ok(addresses);
    }
    let second = match aaaa_result {
        Some(res) => res,
        None => aaaa_fut.await,
    };
    match second {
        Ok(addresses) if !addresses.is_empty() => Ok(addresses),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} has no address"),
        )),
        Err(error) => Err(error),
    }
}

/// One family's plaintext probe, retrying over protected TCP and secondary public DNS.
async fn probe(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    match probe_once(name, upstream, protector, qtype).await {
        Ok(addrs) => Ok(addrs),
        Err(err)
            if upstream == ALIDNS_BOOTSTRAP
                && !matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::InvalidInput
                ) =>
        {
            probe_once(name, DNSPOD_BOOTSTRAP, protector, qtype).await
        }
        Err(err) => Err(err),
    }
}

async fn probe_once(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    let socket = bootstrap_socket(upstream, protector).await?;
    match query_plain(&socket, name, qtype).await? {
        PlainOutcome::Answers(addrs) => Ok(addrs),
        PlainOutcome::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} has no record"),
        )),
        PlainOutcome::RetryTcp => query_tcp_protected(name, upstream, protector, qtype).await,
    }
}

enum PlainOutcome {
    Answers(Vec<IpAddr>),
    NotFound,
    RetryTcp,
}

async fn query_tcp_protected(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    let query = build_query(next_query_id(), name, qtype)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let parsed = parse_query(&query)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let socket = if upstream.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    if let Some(protector) = protector {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            protector.protect_fd(socket.as_raw_fd(), upstream.is_ipv6())?;
        }
        #[cfg(not(unix))]
        protector.protect_none()?;
    }
    tokio::time::timeout(BOOTSTRAP_TCP_TIMEOUT, async move {
        let mut stream = socket.connect(upstream).await?;
        let len = u16::try_from(query.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "query too long"))?;
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(&query).await?;
        let mut len_buf = [0u8; 2];
        stream.read_exact(&mut len_buf).await?;
        let size = usize::from(u16::from_be_bytes(len_buf));
        if size < 12 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short tcp dns"));
        }
        let mut response = vec![0u8; size];
        stream.read_exact(&mut response).await?;
        if !answers_the_question(&query, &parsed, &response) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "dns mismatch"));
        }
        match response[3] & 0x0f {
            3 => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{name} has no record"),
            )),
            0 => scan_answers(&response, qtype)
                .map(|(addresses, _)| addresses)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad dns answer")),
            rcode => Err(io::Error::other(format!("dns upstream rcode {rcode}"))),
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dns tcp upstream timed out"))?
}

async fn bootstrap_socket(
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<tokio::net::UdpSocket> {
    let bind: SocketAddr = if upstream.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = std::net::UdpSocket::bind(bind)?;
    if let Some(protector) = protector {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            protector.protect_fd(socket.as_raw_fd(), upstream.is_ipv6())?;
        }
        #[cfg(not(unix))]
        protector.protect_none()?;
    }
    socket.set_nonblocking(true)?;
    socket.connect(upstream)?;
    tokio::net::UdpSocket::from_std(socket)
}

async fn query_plain(
    socket: &tokio::net::UdpSocket,
    name: &str,
    qtype: u16,
) -> io::Result<PlainOutcome> {
    let query = build_query(next_query_id(), name, qtype)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let parsed = parse_query(&query)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let mut buf = [0u8; 1500];
    for _ in 0..2 {
        socket.send(&query).await?;
        if let Ok(Ok(size)) =
            tokio::time::timeout(BOOTSTRAP_UDP_TIMEOUT, socket.recv(&mut buf)).await
        {
            let response = &buf[..size];
            if !answers_the_question(&query, &parsed, response) {
                continue;
            }
            if response[2] & 0x02 != 0 {
                return Ok(PlainOutcome::RetryTcp);
            }
            match response[3] & 0x0f {
                3 => return Ok(PlainOutcome::NotFound),
                0 => {
                    if let Some((addresses, _)) = scan_answers(response, qtype) {
                        return Ok(PlainOutcome::Answers(addresses));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(PlainOutcome::RetryTcp)
}

fn build_query(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    let mut message = Vec::with_capacity(name.len() + 18);
    message.extend_from_slice(&id.to_be_bytes());
    message.extend_from_slice(&0x0100u16.to_be_bytes());
    message.extend_from_slice(&1u16.to_be_bytes());
    message.extend_from_slice(&[0u8; 6]);
    for label in name.split('.') {
        let length = u8::try_from(label.len())
            .ok()
            .filter(|length| *length <= 63)?;
        if length == 0 {
            return None;
        }
        message.push(length);
        message.extend_from_slice(label.as_bytes());
    }
    message.push(0);
    message.extend_from_slice(&qtype.to_be_bytes());
    message.extend_from_slice(&1u16.to_be_bytes());
    Some(message)
}

fn next_query_id() -> u16 {
    use std::sync::atomic::AtomicU16;
    static NEXT: AtomicU16 = AtomicU16::new(0x1d0f);
    NEXT.fetch_add(0x9e37, std::sync::atomic::Ordering::Relaxed)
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
    let qclass = u16::from_be_bytes([message[pos + 2], message[pos + 3]]);
    pos += 4;
    let arcount = u16::from_be_bytes([message[10], message[11]]);
    let mut edns = None;
    if arcount > 0
        && let Some((_, extra)) = read_name(message, pos)
        && extra + 10 <= message.len()
    {
        // Only the first additional record is inspected: a client states its buffer once,
        // and anything else in that section is not this responder's business.
        let rtype = u16::from_be_bytes([message[extra], message[extra + 1]]);
        if rtype == TYPE_OPT {
            edns = Some(u16::from_be_bytes([message[extra + 2], message[extra + 3]]));
        }
    }
    Some(Query {
        id: u16::from_be_bytes([message[0], message[1]]),
        rd: flags & 0x0100 != 0,
        qtype,
        // Names are case-insensitive, so folding here keeps one cache entry per name
        // instead of one per spelling; the question is still echoed from the raw query.
        name: name.to_ascii_lowercase(),
        qclass,
        question_end: pos,
        edns,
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

/// True when `response` answers this exact query: same id, the response bit, and the same
/// question.
///
/// The id alone is 16 bits, and an answer carrying a different name would otherwise be
/// cached under the name this resolver was asked for.
fn answers_the_question(query: &[u8], parsed: &Query, response: &[u8]) -> bool {
    if response.len() < 12 || response[2] & 0x80 == 0 || response[..2] != query[..2] {
        return false;
    }
    if u16::from_be_bytes([response[4], response[5]]) != 1 {
        return false;
    }
    let Some((name, pos)) = read_name(response, 12) else {
        return false;
    };
    if pos + 4 > response.len() || !name.eq_ignore_ascii_case(&parsed.name) {
        return false;
    }
    u16::from_be_bytes([response[pos], response[pos + 1]]) == parsed.qtype
        && u16::from_be_bytes([response[pos + 2], response[pos + 3]]) == parsed.qclass
}

/// A client that advertises a buffer through EDNS0 gets an answer bounded by it: this
/// responder's own `UDP_LIMIT` stays the ceiling and 512 is the floor RFC 1035 guarantees.
///
/// A limit above `UDP_LIMIT` means the answer travels over a stream, where the advertised
/// datagram size says nothing: an EDNS0 client that advertises 1232 can still read a larger
/// TCP reply, and capping it there would serve a truncated answer over the transport that
/// exists to avoid truncation.
fn effective_limit(limit: usize, parsed: &Query) -> usize {
    if limit > UDP_LIMIT {
        return limit;
    }
    match parsed.edns {
        Some(advertised) => limit.min(usize::from(advertised).max(512)),
        // Without EDNS0 the client never stated a larger buffer, and RFC 1035 promises only
        // 512 bytes: sending more makes a classic stub discard the answer as malformed.
        None => limit.min(512),
    }
}

fn build_response(
    query: &[u8],
    parsed: &Query,
    addresses: &[IpAddr],
    ttl: u32,
    limit: usize,
) -> Vec<u8> {
    let limit = effective_limit(limit, parsed);
    // A UDP answer has to fit one datagram. Records that do not fit are dropped and TC is
    // set, so the client retries over TCP instead of waiting for a reply that never lands.
    //
    // An EDNS0 query also gets its answer bounded by the OPT record this response must carry
    // back, so the budget is spent on that record before any address.
    let opt = usize::from(parsed.edns.is_some()) * OPT_RECORD_LEN;
    let mut used = parsed.question_end + opt;
    let mut listed = 0usize;
    for address in addresses {
        let record = match address {
            IpAddr::V4(_) => 16,
            IpAddr::V6(_) => 28,
        };
        if used + record > limit {
            break;
        }
        used += record;
        listed += 1;
    }
    let truncated = listed < addresses.len();
    let addresses = &addresses[..listed];
    let mut out = Vec::with_capacity(used);
    out.extend_from_slice(&parsed.id.to_be_bytes());
    out.extend_from_slice(&flags(parsed, truncated).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(addresses.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&u16::from(parsed.edns.is_some()).to_be_bytes());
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
    if parsed.edns.is_some() {
        push_opt(&mut out);
    }
    out
}

/// Response flags: QR, recursion available, the echoed recursion-desired bit, and TC.
fn flags(parsed: &Query, truncated: bool) -> u16 {
    let mut flags = 0x8080u16;
    if parsed.rd {
        flags |= 0x0100;
    }
    if truncated {
        flags |= 0x0200;
    }
    flags
}

fn build_error(query: &[u8], parsed: &Query, rcode: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(parsed.question_end + 12);
    out.extend_from_slice(&parsed.id.to_be_bytes());
    let mut header = flags(parsed, false) | u16::from(rcode & 0x0F);
    header &= !0x0200;
    out.extend_from_slice(&header.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&u16::from(parsed.edns.is_some()).to_be_bytes());
    out.extend_from_slice(&query[12..parsed.question_end]);
    if parsed.edns.is_some() {
        push_opt(&mut out);
    }
    out
}

/// Empty answer with TC set: the client retries this name over TCP.
fn build_truncated(query: &[u8], parsed: &Query, rcode: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(parsed.question_end + 12);
    out.extend_from_slice(&parsed.id.to_be_bytes());
    out.extend_from_slice(&(flags(parsed, true) | u16::from(rcode & 0x0F)).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&u16::from(parsed.edns.is_some()).to_be_bytes());
    out.extend_from_slice(&query[12..parsed.question_end]);
    if parsed.edns.is_some() {
        push_opt(&mut out);
    }
    out
}

/// Rewrites every answer TTL to the lifetime the resolver can honor, so the client's cache
/// and the IP-to-domain association expire together.
fn rewrite_answer_ttls(message: &mut [u8], ttl: u32) -> bool {
    if message.len() < 12 {
        return false;
    }
    let ancount = u16::from_be_bytes([message[6], message[7]]);
    let Some((_, mut pos)) = read_name(message, 12) else {
        return false;
    };
    if pos + 4 > message.len() {
        return false;
    }
    pos += 4;
    let ttl = ttl.to_be_bytes();
    for _ in 0..ancount {
        let Some((_, next)) = read_name(message, pos) else {
            return false;
        };
        pos = next;
        if pos + 10 > message.len() {
            return false;
        }
        let rdlen = usize::from(u16::from_be_bytes([message[pos + 8], message[pos + 9]]));
        let rdata = pos + 10;
        if rdata + rdlen > message.len() {
            return false;
        }
        message[pos + 4..pos + 8].copy_from_slice(&ttl);
        pos = rdata + rdlen;
    }
    true
}

/// Extracts A/AAAA records for `qtype` and minimum TTL; rejects empty answers.
fn parse_answers(message: &[u8], qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
    scan_answers(message, qtype).filter(|(addresses, _)| !addresses.is_empty())
}

/// Validates every RR and extracts A/AAAA records for `qtype`, preserving valid NODATA.
fn scan_answers(message: &[u8], qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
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
        min_ttl = min_ttl.min(ttl);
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
        }
        pos = rdata + rdlen;
    }
    Some((addresses, min_ttl.min(MAX_TTL)))
}

#[cfg(test)]
#[path = "dns_tests.rs"]
mod tests;
