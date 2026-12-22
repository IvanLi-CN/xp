//! Bounded IP-to-domain association used by domain routing rules.

use lru::LruCache;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::Instant;

pub(crate) struct DomainAssociation {
    entries: Mutex<LruCache<IpAddr, Entry>>,
}

struct Entry {
    name: String,
    expires: Instant,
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

    pub(crate) fn record(&self, name: &str, addresses: &[IpAddr], expires: Instant) {
        let now = Instant::now();
        if expires <= now {
            return;
        }
        let domain = name.trim_end_matches('.').to_ascii_lowercase();
        let mut entries = self.entries.lock().expect("domains");
        let expired: Vec<_> = entries
            .iter()
            .filter(|(_, entry)| entry.expires <= now)
            .map(|(address, _)| *address)
            .collect();
        for address in expired {
            entries.pop(&address);
        }
        for address in addresses {
            // `put` promotes an existing address and evicts the least-recently-used mapping
            // at capacity, so an address that is still being dialled is not dropped randomly.
            entries.put(
                *address,
                Entry {
                    name: domain.clone(),
                    expires,
                },
            );
        }
    }

    /// The most recent domain whose upstream answer contained `address`, while its TTL is
    /// still live. Literal IPs and names resolved outside this resolver have no association.
    pub(crate) fn lookup(&self, address: IpAddr) -> Option<String> {
        let now = Instant::now();
        let mut entries = self.entries.lock().expect("domains");
        let expired = match entries.get(&address) {
            Some(entry) if entry.expires > now => return Some(entry.name.clone()),
            Some(_) => true,
            None => return None,
        };
        if expired {
            entries.pop(&address);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::time::Duration;

    #[test]
    fn records_live_answers_and_drops_expired_entries() {
        let association = DomainAssociation::new(4096);
        let v4 = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let v6 = IpAddr::V6("2001:db8::7".parse::<Ipv6Addr>().expect("v6"));
        let future = Instant::now() + Duration::from_secs(60);
        association.record("Example.COM.", &[v4, v6], future);
        assert_eq!(association.lookup(v4).as_deref(), Some("example.com"));
        assert_eq!(association.lookup(v6).as_deref(), Some("example.com"));

        let past = Instant::now() - Duration::from_secs(1);
        association.record("old.example", &[v4], past);
        assert_eq!(
            association.lookup(v4).as_deref(),
            Some("example.com"),
            "an already-expired record must not replace a live entry"
        );
        assert_eq!(association.lookup(v6).as_deref(), Some("example.com"));
        association.clear();
        assert!(association.lookup(v4).is_none());
    }

    #[test]
    fn keeps_a_dialled_address_while_one_off_answers_churn() {
        let association = DomainAssociation::new(2);
        let hot = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
        let cold = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 2));
        let other = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 3));
        let future = Instant::now() + Duration::from_secs(60);
        association.record("hot.example", &[hot], future);
        association.record("cold.example", &[cold], future);
        // A dial through the hot address must promote it before the cache fills up again.
        assert_eq!(association.lookup(hot).as_deref(), Some("hot.example"));
        association.record("other.example", &[other], future);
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

    #[test]
    fn expired_mapping_does_not_evict_a_live_one() {
        let association = DomainAssociation::new(2);
        let live = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 11));
        let expiring = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 12));
        let fresh = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 13));
        let future = Instant::now() + Duration::from_secs(60);
        association.record("live.example", &[live], future);
        association.record(
            "soon.example",
            &[expiring],
            Instant::now() + Duration::from_millis(1),
        );
        std::thread::sleep(Duration::from_millis(10));
        association.record("fresh.example", &[fresh], future);
        assert_eq!(association.lookup(live).as_deref(), Some("live.example"));
        assert!(association.lookup(expiring).is_none());
        assert_eq!(association.lookup(fresh).as_deref(), Some("fresh.example"));
    }
}
