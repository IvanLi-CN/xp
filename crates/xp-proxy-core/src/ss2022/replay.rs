//! Bounded replay cache for salts and UDP packet identities.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Inner {
    entries: HashMap<Vec<u8>, Instant>,
    order: VecDeque<(Vec<u8>, Instant)>,
    duplicates: u64,
    evictions: u64,
}

/// FIFO cache with expiry. Insertions beyond capacity evict the oldest entry so a
/// flood can never grow the cache past its configured bound.
pub struct ReplayCache {
    capacity: usize,
    ttl: Duration,
    inner: Mutex<Inner>,
}

impl ReplayCache {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Returns `false` when `salt` was already seen. Expired entries are dropped
    /// first so a long-lived listener keeps a working window.
    pub fn check_and_insert(&self, salt: &[u8]) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        while let Some((key, inserted)) = inner.order.front() {
            if now.duration_since(*inserted) < self.ttl {
                break;
            }
            let key = key.clone();
            inner.order.pop_front();
            inner.entries.remove(&key);
        }
        if inner.entries.contains_key(salt) {
            inner.duplicates += 1;
            return false;
        }
        let key = salt.to_vec();
        inner.entries.insert(key.clone(), now);
        inner.order.push_back((key, now));
        while inner.entries.len() > self.capacity {
            if let Some((oldest, _)) = inner.order.pop_front() {
                inner.entries.remove(&oldest);
                inner.evictions += 1;
            }
        }
        true
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn duplicates(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .duplicates
    }

    pub fn evictions(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .evictions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_and_capacity_accounting() {
        let cache = ReplayCache::new(4, Duration::from_secs(60));
        assert!(cache.check_and_insert(b"a"));
        assert!(!cache.check_and_insert(b"a"));
        assert_eq!(cache.duplicates(), 1);
        for salt in [b"b", b"c", b"d", b"e"] {
            assert!(cache.check_and_insert(salt));
        }
        assert_eq!(cache.len(), 4);
        assert_eq!(cache.evictions(), 1);
        assert!(cache.check_and_insert(b"a"));
    }

    #[test]
    fn expired_entries_are_dropped() {
        let cache = ReplayCache::new(4, Duration::from_millis(1));
        assert!(cache.check_and_insert(b"a"));
        std::thread::sleep(Duration::from_millis(5));
        assert!(cache.check_and_insert(b"a"));
        assert_eq!(cache.len(), 1);
    }
}
