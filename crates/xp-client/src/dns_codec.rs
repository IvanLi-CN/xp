//! DNS wire codec and response construction (ADR 0062).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub(crate) const TYPE_A: u16 = 1;
pub(crate) const TYPE_AAAA: u16 = 28;
pub(crate) const TYPE_OPT: u16 = 41;
pub(crate) const TYPE_SVCB: u16 = 64;
pub(crate) const TYPE_HTTPS: u16 = 65;

pub(crate) const MAX_NAME_STEPS: usize = 128;
/// Largest UDP answer this responder sends; a bigger one is truncated with TC set so the
/// client retries over TCP instead of waiting for a datagram the stack cannot carry.
pub(crate) const UDP_LIMIT: usize = 1232;

/// Largest answer the stream transport carries. A TCP reply is framed by a 16-bit length, so
/// this is the framing bound rather than a statement about the client's receive buffer.
pub(crate) const STREAM_LIMIT: usize = u16::MAX as usize;

/// Upper bound on cached and advertised record lifetimes.
pub(crate) const MAX_TTL: u32 = 3600;

pub(crate) const CLASS_IN: u16 = 1;

/// Wire size of the OPT pseudo-record this responder appends: root name, type, advertised
/// payload, extended rcode and version, then an empty RDATA length.
pub(crate) const OPT_RECORD_LEN: usize = 11;

/// RFC 6891 requires the responder to carry an OPT record whenever the query had one; the
/// answer would otherwise look like a plain DNS answer to an EDNS0 client.
pub(crate) fn push_opt(out: &mut Vec<u8>) {
    out.push(0);
    out.extend_from_slice(&TYPE_OPT.to_be_bytes());
    out.extend_from_slice(&(UDP_LIMIT as u16).to_be_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&0u16.to_be_bytes());
}

/// One parsed question, plus the offsets needed to echo it.
pub(crate) struct Query {
    pub(crate) id: u16,
    pub(crate) rd: bool,
    pub(crate) name: String,
    pub(crate) qtype: u16,
    pub(crate) qclass: u16,
    pub(crate) question_end: usize,
    /// UDP payload size the client advertised with an `OPT` record; it is the only statement
    /// of how large an answer that client can receive.
    pub(crate) edns: Option<u16>,
}

pub(crate) fn build_query(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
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

pub(crate) fn next_query_id() -> u16 {
    use std::sync::atomic::AtomicU16;
    static NEXT: AtomicU16 = AtomicU16::new(0x1d0f);
    NEXT.fetch_add(0x9e37, std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn parse_query(message: &[u8]) -> Option<Query> {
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
pub(crate) fn read_name(message: &[u8], start: usize) -> Option<(String, usize)> {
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
pub(crate) fn answers_the_question(query: &[u8], parsed: &Query, response: &[u8]) -> bool {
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
pub(crate) fn effective_limit(limit: usize, parsed: &Query) -> usize {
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

pub(crate) fn build_response(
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
pub(crate) fn flags(parsed: &Query, truncated: bool) -> u16 {
    let mut flags = 0x8080u16;
    if parsed.rd {
        flags |= 0x0100;
    }
    if truncated {
        flags |= 0x0200;
    }
    flags
}

pub(crate) fn build_error(query: &[u8], parsed: &Query, rcode: u8) -> Vec<u8> {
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
pub(crate) fn build_truncated(query: &[u8], parsed: &Query, rcode: u8) -> Vec<u8> {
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

/// Rewrites every answer TTL to the lifetime the resolver can honor for its answer cache;
/// IP-to-domain associations use their own bounded grace window.
pub(crate) fn rewrite_answer_ttls(message: &mut [u8], ttl: u32) -> bool {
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
pub(crate) fn parse_answers(message: &[u8], qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
    if message.get(3).map_or(0, |byte| byte & 0x0f) != 0 {
        return None;
    }
    scan_answers(message, qtype).filter(|(addresses, _)| !addresses.is_empty())
}

/// Validates every RR and extracts A/AAAA records for `qtype`, preserving valid NODATA.
pub(crate) fn scan_answers(message: &[u8], qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
    if message.len() < 12 {
        return None;
    }
    let ancount = u16::from_be_bytes([message[6], message[7]]);
    let (_, mut pos) = read_name(message, 12)?;
    if pos + 4 > message.len() {
        return None;
    }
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
