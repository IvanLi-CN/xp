//! Bounded IP-to-domain mapping used by redir-host and sniff fallback (ADR 0062).

use lru::LruCache;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Fixed retention window for redir-host associations. It is independent of the upstream
/// DNS TTL so short-TTL CDN answers survive OS/browser caches, while stale shared-CDN
/// mappings are still bounded.
const MAPPING_GRACE_TTL: Duration = Duration::from_secs(600);

struct Mapping {
    domain: String,
    recorded: Instant,
}

pub(crate) struct DomainAssociation {
    entries: Mutex<LruCache<IpAddr, Mapping>>,
}

impl DomainAssociation {
    pub(crate) fn new(capacity: usize) -> Self {
        let capacity = NonZeroUsize::new(capacity.max(1)).expect("capacity is non-zero");
        Self {
            entries: Mutex::new(LruCache::new(capacity)),
        }
    }

    pub(crate) fn clear(&self) {
        self.entries.lock().expect("domains").clear();
    }

    /// Records the most recent domain for each address within the fixed grace window.
    pub(crate) fn record(&self, name: &str, addresses: &[IpAddr]) {
        self.record_at(name, addresses, Instant::now());
    }

    fn record_at(&self, name: &str, addresses: &[IpAddr], now: Instant) {
        let domain = name.trim_end_matches('.').to_ascii_lowercase();
        if domain.is_empty() {
            return;
        }
        let mut entries = self.entries.lock().expect("domains");
        for address in addresses {
            entries.put(
                *address,
                Mapping {
                    domain: domain.clone(),
                    recorded: now,
                },
            );
        }
    }

    /// The most recent domain whose answer contained `address`.
    pub(crate) fn lookup(&self, address: IpAddr) -> Option<String> {
        let now = Instant::now();
        let mut entries = self.entries.lock().expect("domains");
        let (expired, domain) = match entries.get(&address) {
            Some(mapping) => (
                now.saturating_duration_since(mapping.recorded) >= MAPPING_GRACE_TTL,
                Some(mapping.domain.clone()),
            ),
            None => return None,
        };
        if expired {
            entries.pop(&address);
            return None;
        }
        domain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn records_answers_within_grace_window() {
        let association = DomainAssociation::new(4096);
        let v4 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let v6 = IpAddr::V6("2001:db8::7".parse::<Ipv6Addr>().expect("v6"));
        association.record("Example.COM.", &[v4, v6]);
        assert_eq!(association.lookup(v4).as_deref(), Some("example.com"));
        assert_eq!(association.lookup(v6).as_deref(), Some("example.com"));
        association.record("latest.example", &[v4]);
        assert_eq!(association.lookup(v4).as_deref(), Some("latest.example"));
        association.clear();
        assert!(association.lookup(v4).is_none());
    }

    #[test]
    fn expires_mapping_after_grace_window() {
        let association = DomainAssociation::new(4096);
        let v4 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 8));
        association.record_at("old.example", &[v4], Instant::now() - MAPPING_GRACE_TTL);
        assert!(association.lookup(v4).is_none());
        association.record_at(
            "fresh.example",
            &[v4],
            Instant::now() - MAPPING_GRACE_TTL + Duration::from_secs(5),
        );
        assert_eq!(association.lookup(v4).as_deref(), Some("fresh.example"));
    }

    #[test]
    fn keeps_a_dialled_address_while_one_off_answers_churn() {
        let association = DomainAssociation::new(2);
        let hot = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
        let cold = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 2));
        let other = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 3));
        association.record("hot.example", &[hot]);
        association.record("cold.example", &[cold]);
        assert_eq!(association.lookup(hot).as_deref(), Some("hot.example"));
        association.record("other.example", &[other]);
        assert_eq!(
            association.lookup(hot).as_deref(),
            Some("hot.example"),
            "the recently used mapping must survive the eviction"
        );
        assert!(
            association.lookup(cold).is_none(),
            "the least-recently-used mapping is the one evicted"
        );
    }
}
