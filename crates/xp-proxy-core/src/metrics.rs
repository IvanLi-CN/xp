use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Debug, Default)]
pub struct TrafficCounter {
    uplink_bytes: AtomicU64,
    downlink_bytes: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficSnapshot {
    pub uplink_bytes: u64,
    pub downlink_bytes: u64,
}

impl TrafficCounter {
    pub fn add_uplink(&self, bytes: u64) {
        self.uplink_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_downlink(&self, bytes: u64) {
        self.downlink_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> TrafficSnapshot {
        TrafficSnapshot {
            uplink_bytes: self.uplink_bytes.load(Ordering::Relaxed),
            downlink_bytes: self.downlink_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Cumulative counters for one membership.
///
/// A membership is one `(user_id, endpoint_id)` pair as published by XP. Counters
/// are only ever increased and live for the process lifetime of one key; XP
/// tolerates a decrease as a counter reset.
#[derive(Debug, Default)]
pub struct MembershipTrafficCounter {
    counter: TrafficCounter,
}

impl MembershipTrafficCounter {
    pub fn add_uplink(&self, bytes: u64) {
        self.counter.add_uplink(bytes);
    }

    pub fn add_downlink(&self, bytes: u64) {
        self.counter.add_downlink(bytes);
    }

    pub fn snapshot(&self) -> TrafficSnapshot {
        self.counter.snapshot()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipTrafficStats {
    pub user_id: String,
    pub endpoint_id: String,
    pub uplink_total: u64,
    pub downlink_total: u64,
}

/// Process-wide registry of membership counters.
///
/// XP names the exact membership set on every generation, so the registry is not
/// grown by connection attempts: [`Self::sync`] creates counters for named members
/// and drops counters for members a generation no longer names. Lookups happen once
/// per accepted connection, so the lock never sits on the relay hot path.
#[derive(Debug, Default)]
pub struct MembershipTrafficRegistry {
    members: RwLock<BTreeMap<(String, String), Arc<MembershipTrafficCounter>>>,
}

impl MembershipTrafficRegistry {
    /// Replaces the tracked member set with `memberships`, preserving counters for
    /// members that survive.
    pub fn sync(&self, memberships: &[(String, String)]) {
        let mut members = self.members.write().expect("membership registry poisoned");
        members.retain(|(user_id, endpoint_id), _| {
            memberships.iter().any(|(member_user, member_endpoint)| {
                member_user == user_id && member_endpoint == endpoint_id
            })
        });
        for (user_id, endpoint_id) in memberships {
            members
                .entry((user_id.clone(), endpoint_id.clone()))
                .or_insert_with(|| Arc::new(MembershipTrafficCounter::default()));
        }
    }

    pub fn get(&self, user_id: &str, endpoint_id: &str) -> Option<Arc<MembershipTrafficCounter>> {
        self.members
            .read()
            .expect("membership registry poisoned")
            .get(&(user_id.to_string(), endpoint_id.to_string()))
            .cloned()
    }

    /// Sorted by `(user_id, endpoint_id)` so responses are deterministic.
    pub fn snapshot(&self) -> Vec<MembershipTrafficStats> {
        let members = self.members.read().expect("membership registry poisoned");
        members
            .iter()
            .map(|((user_id, endpoint_id), counter)| {
                let totals = counter.snapshot();
                MembershipTrafficStats {
                    user_id: user_id.clone(),
                    endpoint_id: endpoint_id.clone(),
                    uplink_total: totals.uplink_bytes,
                    downlink_total: totals.downlink_bytes,
                }
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.members
            .read()
            .expect("membership registry poisoned")
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_uplink_and_downlink_bytes() {
        let counter = TrafficCounter::default();
        counter.add_uplink(7);
        counter.add_downlink(11);
        assert_eq!(
            counter.snapshot(),
            TrafficSnapshot {
                uplink_bytes: 7,
                downlink_bytes: 11,
            }
        );
    }

    #[test]
    fn isolates_membership_counters() {
        let registry = MembershipTrafficRegistry::default();
        registry.sync(&[
            ("user-a".to_string(), "endpoint-a".to_string()),
            ("user-b".to_string(), "endpoint-a".to_string()),
        ]);
        let first = registry.get("user-a", "endpoint-a").unwrap();
        let second = registry.get("user-b", "endpoint-a").unwrap();
        first.add_uplink(10);
        first.add_downlink(20);
        second.add_uplink(1);

        let stats = registry.snapshot();
        assert_eq!(
            stats,
            vec![
                MembershipTrafficStats {
                    user_id: "user-a".into(),
                    endpoint_id: "endpoint-a".into(),
                    uplink_total: 10,
                    downlink_total: 20,
                },
                MembershipTrafficStats {
                    user_id: "user-b".into(),
                    endpoint_id: "endpoint-a".into(),
                    uplink_total: 1,
                    downlink_total: 0,
                },
            ]
        );
    }

    #[test]
    fn same_membership_returns_the_same_counter() {
        let registry = MembershipTrafficRegistry::default();
        registry.sync(&[("user-a".to_string(), "endpoint-a".to_string())]);
        registry.get("user-a", "endpoint-a").unwrap().add_uplink(5);
        registry.get("user-a", "endpoint-a").unwrap().add_uplink(6);
        assert_eq!(registry.snapshot()[0].uplink_total, 11);
    }

    #[test]
    fn snapshot_names_every_served_membership_including_zero() {
        // XP treats the snapshot set as the Traffic Scope: a served membership with no
        // traffic yet must still appear, otherwise absence would be indistinguishable
        // from an endpoint this data plane does not serve.
        let registry = MembershipTrafficRegistry::default();
        registry.sync(&[
            ("user-a".to_string(), "endpoint-a".to_string()),
            ("user-b".to_string(), "endpoint-b".to_string()),
        ]);

        let stats = registry.snapshot();

        assert_eq!(stats.len(), 2);
        assert!(stats.iter().all(|stat| stat.uplink_total == 0));
        assert!(stats.iter().all(|stat| stat.downlink_total == 0));
        assert!(
            stats
                .iter()
                .any(|stat| { stat.user_id == "user-a" && stat.endpoint_id == "endpoint-a" })
        );
        assert!(
            stats
                .iter()
                .any(|stat| { stat.user_id == "user-b" && stat.endpoint_id == "endpoint-b" })
        );
    }

    #[test]
    fn sync_drops_absent_memberships_only() {
        let registry = MembershipTrafficRegistry::default();
        registry.sync(&[
            ("user-a".to_string(), "endpoint-a".to_string()),
            ("user-b".to_string(), "endpoint-a".to_string()),
        ]);
        registry.get("user-a", "endpoint-a").unwrap().add_uplink(9);
        registry.get("user-b", "endpoint-a").unwrap().add_uplink(4);

        registry.sync(&[("user-a".to_string(), "endpoint-a".to_string())]);

        let stats = registry.snapshot();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].user_id, "user-a");
        assert_eq!(stats[0].uplink_total, 9);
    }

    #[test]
    fn sync_preserves_surviving_counters_across_generations() {
        let registry = MembershipTrafficRegistry::default();
        registry.sync(&[("user-a".to_string(), "endpoint-a".to_string())]);
        registry.get("user-a", "endpoint-a").unwrap().add_uplink(12);
        registry.sync(&[
            ("user-a".to_string(), "endpoint-a".to_string()),
            ("user-b".to_string(), "endpoint-b".to_string()),
        ]);
        assert_eq!(registry.snapshot()[0].uplink_total, 12);
    }

    #[test]
    fn empty_registry_reports_empty() {
        let registry = MembershipTrafficRegistry::default();
        assert!(registry.is_empty());
        registry.sync(&[("user-a".to_string(), "endpoint-a".to_string())]);
        assert!(!registry.is_empty());
        assert!(registry.get("user-c", "endpoint-a").is_none());
    }
}
