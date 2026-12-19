//! Local DNS responder (ADR 0049).
//! Queries are answered from a bounded cache; misses are forwarded to the configured
//! upstream over a TCP flow through the tunnel. There is no plaintext fallback: when the
//! tunnel is unavailable the responder returns `SERVFAIL`.

use crate::dispatch::Dispatcher;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use xp_transport::Target;

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_OPT: u16 = 41;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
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
    cache_capacity: usize,
    cache: Mutex<HashMap<(String, u16), CacheEntry>>,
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
        Self {
            upstream,
            cache_capacity: cache_capacity.max(16),
            cache: Mutex::new(HashMap::new()),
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
        let entry = cache.get(&key)?;
        if entry.expires <= now {
            cache.remove(&key);
            return None;
        }
        // Advertising the full TTL again or flooring a short remainder would both outlive the
        // record on the client side, so a near-expiry hit reports exactly what is left.
        let left = u32::try_from(entry.expires.duration_since(now).as_secs()).unwrap_or(MAX_TTL);
        Some((entry.addresses.clone(), left.min(MAX_TTL)))
    }

    fn store(&self, name: &str, qtype: u16, addresses: Vec<IpAddr>, ttl: u32) {
        if ttl == 0 {
            // TTL 0 means "do not cache": the upstream is forcing a re-resolution.
            return;
        }
        let mut addresses = addresses;
        addresses.truncate(MAX_CACHED_ADDRESSES);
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
        let Some(response) = upstream else {
            return build_error(query, parsed, 2);
        };
        if !answers_the_question(query, parsed, &response) {
            return build_error(query, parsed, 2);
        }
        if let Some((addresses, ttl)) = parse_answers(&response, parsed.qtype)
            && self.generation.load(Ordering::SeqCst) == generation
        {
            self.store(&parsed.name, parsed.qtype, addresses, ttl);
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
        let size = usize::from(u16::from_be_bytes(len_buf));
        if size < 12 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short dns response",
            ));
        }
        let mut response = vec![0u8; size];
        flow.read_exact(&mut response).await?;
        Ok(response)
    }
}

/// Resolves `name` without the system resolver.
///
/// The router's own resolver points back at this client, so a bootstrapping lookup
/// through `getaddrinfo` would close a loop on itself. Queries go straight to
/// `upstream` in plaintext and, on Linux, leave through `bind_iface`.
pub async fn resolve_host(
    name: &str,
    upstream: SocketAddr,
    bind_iface: Option<&str>,
) -> io::Result<Vec<IpAddr>> {
    // Both families are asked at once. This lookup gates the first dial, and asking A then
    // AAAA spends a whole upstream timeout on every AAAA-only name.
    let (first, second) = tokio::join!(
        probe(name, upstream, bind_iface, TYPE_A),
        probe(name, upstream, bind_iface, TYPE_AAAA),
    );
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("no address for {name}"));
    for result in [first, second] {
        match result {
            Ok(addresses) if !addresses.is_empty() => return Ok(addresses),
            Ok(_) => {
                last = io::Error::new(io::ErrorKind::NotFound, format!("{name} has no address"))
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// One family's plaintext probe, on its own socket so the two joins cannot read each other's
/// answer.
async fn probe(
    name: &str,
    upstream: SocketAddr,
    bind_iface: Option<&str>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    let socket = bootstrap_socket(upstream, bind_iface).await?;
    query_plain(&socket, name, qtype).await
}

async fn bootstrap_socket(
    upstream: SocketAddr,
    iface: Option<&str>,
) -> io::Result<tokio::net::UdpSocket> {
    let bind: SocketAddr = if upstream.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = std::net::UdpSocket::bind(bind)?;
    if let Some(iface) = iface {
        bind_device(&socket, iface)?;
    }
    socket.set_nonblocking(true)?;
    socket.connect(upstream)?;
    tokio::net::UdpSocket::from_std(socket)
}

#[cfg(target_os = "linux")]
fn bind_device(socket: &std::net::UdpSocket, iface: &str) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let name = iface.as_bytes();
    if name.is_empty() || name.len() >= 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid interface name",
        ));
    }
    // SAFETY: the option value is a readable slice of `name` and its length is passed
    // alongside; the fd is valid for the duration of the call.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            name.as_ptr().cast(),
            name.len() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn bind_device(_socket: &std::net::UdpSocket, _iface: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "binding a socket to an interface requires Linux",
    ))
}

async fn query_plain(
    socket: &tokio::net::UdpSocket,
    name: &str,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    let query = build_query(next_query_id(), name, qtype)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let parsed = parse_query(&query)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let mut buf = [0u8; 1500];
    let mut last = io::Error::new(io::ErrorKind::TimedOut, "dns upstream did not answer");
    for _ in 0..2 {
        socket.send(&query).await?;
        match tokio::time::timeout(UPSTREAM_TIMEOUT, socket.recv(&mut buf)).await {
            Ok(Ok(size)) => {
                let response = &buf[..size];
                // The 16-bit id alone is not an answer: a same-id datagram for another name
                // or a SERVFAIL/empty reply must not end the retry loop or be dialed as data.
                if !answers_the_question(&query, &parsed, response) || response[3] & 0x0f != 0 {
                    continue;
                }
                if let Some((addresses, _)) = parse_answers(response, qtype) {
                    return Ok(addresses);
                }
                continue;
            }
            Ok(Err(error)) => last = error,
            Err(_) => last = io::Error::new(io::ErrorKind::TimedOut, "dns upstream timed out"),
        }
    }
    Err(last)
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

    /// Adds the OPT pseudo-record an EDNS0 resolver puts in its query.
    fn edns_query(name: &str, qtype: u16, payload: u16) -> Vec<u8> {
        let mut message = query(name, qtype);
        message[11] = 1;
        message.push(0);
        message.extend_from_slice(&TYPE_OPT.to_be_bytes());
        message.extend_from_slice(&payload.to_be_bytes());
        message.extend_from_slice(&[0u8; 4]);
        message.extend_from_slice(&0u16.to_be_bytes());
        message
    }
    fn query(name: &str, qtype: u16) -> Vec<u8> {
        build_query(0x1234, name, qtype).expect("query")
    }

    #[test]
    fn cached_answers_report_the_remaining_ttl() {
        let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
        resolver.store(
            "example.com",
            TYPE_A,
            vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
            120,
        );
        let (addresses, ttl) = resolver.lookup("example.com", TYPE_A).expect("hit");
        assert_eq!(addresses.len(), 1);
        assert!((MIN_TTL..=120).contains(&ttl), "ttl {ttl}");
    }

    #[test]
    fn rejects_a_name_that_cannot_be_encoded() {
        assert!(build_query(1, "", TYPE_A).is_none());
        let long = "a".repeat(64);
        assert!(build_query(1, &long, TYPE_A).is_none());
    }

    #[test]
    fn truncates_a_reply_that_cannot_fit_one_datagram() {
        let message = query("example.com", TYPE_A);
        let parsed = parse_query(&message).expect("query");
        let many: Vec<IpAddr> = (0..200)
            .map(|index| IpAddr::V4(Ipv4Addr::new(10, 0, index, 1)))
            .collect();
        let response = build_response(&message, &parsed, &many, 60, UDP_LIMIT);
        assert!(response.len() <= UDP_LIMIT, "{}", response.len());
        assert_eq!(
            u16::from_be_bytes([response[2], response[3]]) & 0x0200,
            0x0200
        );
    }

    #[test]
    fn answers_an_edns_query_with_an_opt_record() {
        let message = edns_query("example.com", TYPE_A, 4096);
        let parsed = parse_query(&message).expect("query");
        assert_eq!(parsed.edns, Some(4096));
        let response = build_response(
            &message,
            &parsed,
            &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            120,
            UDP_LIMIT,
        );
        // The response carries its own OPT rather than echoing the client's advertised
        // size: a larger statement here would invite a datagram this responder never sends.
        assert_eq!(
            u16::from_be_bytes([response[10], response[11]]),
            1,
            "arcount"
        );
        let opt = response.len() - OPT_RECORD_LEN;
        assert_eq!(
            u16::from_be_bytes([response[opt + 1], response[opt + 2]]),
            TYPE_OPT
        );
        assert_eq!(
            u16::from_be_bytes([response[opt + 3], response[opt + 4]]),
            UDP_LIMIT as u16
        );
    }

    #[test]
    fn bounds_the_answer_by_the_advertised_buffer() {
        let message = edns_query("example.com", TYPE_A, 512);
        let parsed = parse_query(&message).expect("query");
        let many: Vec<IpAddr> = (0..200)
            .map(|index| IpAddr::V4(Ipv4Addr::new(10, 0, index, 1)))
            .collect();
        let response = build_response(&message, &parsed, &many, 60, UDP_LIMIT);
        assert!(response.len() <= 512, "{}", response.len());
        assert_eq!(
            u16::from_be_bytes([response[2], response[3]]) & 0x0200,
            0x0200
        );
    }

    #[test]
    fn leaves_a_plain_query_without_an_opt_record() {
        let message = query("example.com", TYPE_A);
        let parsed = parse_query(&message).expect("query");
        assert_eq!(parsed.edns, None);
        let response = build_response(
            &message,
            &parsed,
            &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
            120,
            UDP_LIMIT,
        );
        assert_eq!(
            u16::from_be_bytes([response[10], response[11]]),
            0,
            "arcount"
        );
    }

    #[test]
    fn folds_the_cache_key_case() {
        let upper = parse_query(&query("Example.COM", TYPE_A)).expect("query");
        let lower = parse_query(&query("example.com", TYPE_A)).expect("query");
        assert_eq!(upper.name, lower.name);
    }

    #[test]
    fn does_not_cache_a_zero_ttl() {
        let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
        resolver.store(
            "example.com",
            TYPE_A,
            vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
            0,
        );
        assert!(resolver.lookup("example.com", TYPE_A).is_none());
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
            UDP_LIMIT,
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
        let truncated = build_truncated(&message, &parsed, 3);
        assert_eq!(truncated[3] & 0x0F, 3);
        assert_eq!(
            u16::from_be_bytes([truncated[2], truncated[3]]) & 0x0200,
            0x0200
        );
    }

    #[test]
    fn does_not_extend_the_remaining_ttl() {
        let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
        resolver.store(
            "example.com",
            TYPE_A,
            vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
            30,
        );
        // `store` floors the lifetime, so a short remainder is only reachable by an entry
        // that has already aged.
        {
            let mut cache = resolver.cache.lock().expect("cache");
            let entry = cache
                .get_mut(&("example.com".to_owned(), TYPE_A))
                .expect("cached");
            entry.expires = Instant::now() + Duration::from_secs(3);
        }
        let (_, ttl) = resolver.lookup("example.com", TYPE_A).expect("hit");
        assert!(ttl <= 3, "ttl {ttl}");
    }

    #[test]
    fn rejects_an_answer_to_a_different_question() {
        let asked = query("example.com", TYPE_A);
        let parsed_asked = parse_query(&asked).expect("query");
        let honest = build_response(
            &asked,
            &parsed_asked,
            &[IpAddr::V4(Ipv4Addr::new(6, 6, 6, 6))],
            60,
            UDP_LIMIT,
        );
        assert!(answers_the_question(&asked, &parsed_asked, &honest));
        let other = query("evil.example", TYPE_A);
        let parsed_other = parse_query(&other).expect("query");
        let poison = build_response(
            &other,
            &parsed_other,
            &[IpAddr::V4(Ipv4Addr::new(6, 6, 6, 6))],
            60,
            UDP_LIMIT,
        );
        assert!(!answers_the_question(&asked, &parsed_asked, &poison));
    }

    #[test]
    fn ignores_responses() {
        let mut message = query("example.com", TYPE_A);
        message[2] |= 0x80;
        assert!(parse_query(&message).is_none());
    }
}
