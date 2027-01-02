//! Bounded in-memory fake-ip pool (ADR 0062).

use lru::LruCache;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::num::NonZeroUsize;
use std::sync::Mutex;

pub(crate) struct FakeIpPool {
    range: Range,
    inner: Mutex<Inner>,
}

#[derive(Debug, Clone, Copy)]
struct Range {
    network: u32,
    broadcast: u32,
    gateway: u32,
    first: u32,
}

struct Inner {
    next: u32,
    host_to_ip: LruCache<String, Ipv4Addr>,
    ip_to_host: HashMap<Ipv4Addr, String>,
}

impl FakeIpPool {
    pub(crate) fn new(range: &str, capacity: usize) -> Option<Self> {
        let range = parse_range(range)?;
        let capacity = NonZeroUsize::new(capacity.max(1))?;
        Some(Self {
            range,
            inner: Mutex::new(Inner {
                next: range.first,
                host_to_ip: LruCache::new(capacity),
                ip_to_host: HashMap::with_capacity(capacity.get()),
            }),
        })
    }

    pub(crate) fn contains(&self, ip: Ipv4Addr) -> bool {
        let raw = u32::from(ip);
        raw >= self.range.network && raw <= self.range.broadcast
    }

    pub(crate) fn allocate(&self, domain: &str) -> Option<Ipv4Addr> {
        let host = normalize(domain);
        if host.is_empty() {
            return None;
        }
        let mut inner = self.inner.lock().expect("fake-ip pool");
        if let Some(ip) = inner.host_to_ip.get(&host) {
            return Some(*ip);
        }
        let total = self
            .range
            .broadcast
            .saturating_sub(self.range.network)
            .saturating_add(1);
        for _ in 0..total {
            let candidate = inner.next;
            inner.next = if candidate >= self.range.broadcast {
                self.range.first
            } else {
                candidate + 1
            };
            if candidate == self.range.network
                || candidate == self.range.gateway
                || candidate == self.range.broadcast
            {
                continue;
            }
            let ip = Ipv4Addr::from(candidate);
            if let Some(previous) = inner.ip_to_host.remove(&ip) {
                inner.host_to_ip.pop(&previous);
            }
            if let Some((_, evicted_ip)) = inner.host_to_ip.push(host.clone(), ip) {
                inner.ip_to_host.remove(&evicted_ip);
            }
            inner.ip_to_host.insert(ip, host.clone());
            return Some(ip);
        }
        None
    }

    pub(crate) fn lookup(&self, ip: Ipv4Addr) -> Option<String> {
        let mut inner = self.inner.lock().expect("fake-ip pool");
        let host = inner.ip_to_host.get(&ip)?.clone();
        if inner.host_to_ip.get(&host).copied() == Some(ip) {
            Some(host)
        } else {
            inner.ip_to_host.remove(&ip);
            None
        }
    }

    pub(crate) fn clear(&self) {
        let mut inner = self.inner.lock().expect("fake-ip pool");
        inner.host_to_ip.clear();
        inner.ip_to_host.clear();
        inner.next = self.range.first;
    }
}

fn normalize(domain: &str) -> String {
    domain.trim_end_matches('.').to_ascii_lowercase()
}

fn parse_range(raw: &str) -> Option<Range> {
    let (addr, prefix) = raw.trim().split_once('/')?;
    let ip: Ipv4Addr = addr.parse().ok()?;
    let prefix: u32 = prefix.parse().ok()?;
    if prefix > 32 {
        return None;
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let address = u32::from(ip);
    let network = address & mask;
    let broadcast = network | !mask;
    if broadcast <= network + 2 {
        return None;
    }
    let gateway = network + 1;
    let first = (network + 4).min(broadcast - 1);
    Some(Range {
        network,
        broadcast,
        gateway,
        first,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_and_wraps_without_ttl() {
        let pool = FakeIpPool::new("198.18.0.1/16", 4).expect("pool");
        let first = pool.allocate("Example.COM.").expect("first");
        assert_eq!(first, Ipv4Addr::new(198, 18, 0, 4));
        assert_eq!(pool.lookup(first).as_deref(), Some("example.com"));
        assert_eq!(pool.allocate("example.com"), Some(first));
        assert_eq!(
            pool.allocate("other.example"),
            Some(Ipv4Addr::new(198, 18, 0, 5))
        );
        assert!(pool.contains(first));
        assert!(!pool.contains(Ipv4Addr::new(192, 168, 1, 1)));
    }

    #[test]
    fn lookup_refreshes_host_lru_and_evicts_both_maps() {
        let pool = FakeIpPool::new("198.18.0.1/16", 2).expect("pool");
        let a = pool.allocate("a.example").expect("a");
        let b = pool.allocate("b.example").expect("b");
        assert_eq!(pool.lookup(a).as_deref(), Some("a.example"));
        let c = pool.allocate("c.example").expect("c");
        // Public lookup() lazily drops stale reverse entries; length checks catch leaks.
        {
            let inner = pool.inner.lock().expect("fake-ip pool");
            assert_eq!(inner.host_to_ip.len(), 2);
            assert_eq!(
                inner.ip_to_host.len(),
                2,
                "eviction must drop reverse index"
            );
        }
        assert_eq!(pool.lookup(b), None, "b must be evicted from ip_to_host");
        assert_eq!(pool.lookup(a).as_deref(), Some("a.example"));
        assert_eq!(pool.lookup(c).as_deref(), Some("c.example"));
        assert_eq!(
            pool.allocate("a.example"),
            Some(a),
            "a must remain in host_to_ip LRU after lookup"
        );
        let b2 = pool.allocate("b.example").expect("b again");
        assert_ne!(b, b2);
        assert_eq!(pool.lookup(b), None);
        assert_eq!(pool.lookup(b2).as_deref(), Some("b.example"));
        pool.clear();
        assert_eq!(pool.lookup(a), None);
        assert_eq!(pool.allocate("a.example"), Some(a));
    }
}
