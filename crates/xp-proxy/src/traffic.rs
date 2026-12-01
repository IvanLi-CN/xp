//! Per-connection traffic accounting.
//!
//! Every byte a native session relays is added to the process-wide total. When the
//! session belongs to a membership that the active snapshot names, the same byte is
//! also added to that membership's counter, which XP samples for Node/User traffic.
//!
//! A snapshot that names memberships also names its authorization scope: a
//! credential outside that set is rejected, which is how a quota ban reaches the
//! data plane. Legacy snapshots without membership identity stay fail-open and
//! count such traffic toward the process total only.

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use uuid::Uuid;
use xp_proxy_core::{
    MembershipTrafficCounter, MembershipTrafficRegistry, MembershipTrafficStats, TrafficCounter,
    control::UserSnapshot,
};

/// One membership as published by XP.
pub(crate) type Membership = (String, String);

/// Process-wide state shared by every accepted connection.
pub(crate) struct TrafficContext {
    global: Arc<TrafficCounter>,
    registry: Arc<MembershipTrafficRegistry>,
    /// Whether the active snapshot declares its membership set.
    ///
    /// A snapshot written before membership identity existed keeps the legacy
    /// uuid-only authorization rule. Once membership identity is present, the
    /// snapshot's membership set is the authorization set.
    membership_admission: AtomicBool,
    /// Loopback peers opened by the activation self-test. Their bytes stay out of
    /// every membership counter.
    self_tests: std::sync::Mutex<HashSet<SocketAddr>>,
}

impl TrafficContext {
    pub(crate) fn fresh() -> Self {
        Self {
            global: Arc::new(TrafficCounter::default()),
            registry: Arc::new(MembershipTrafficRegistry::default()),
            membership_admission: AtomicBool::new(false),
            self_tests: std::sync::Mutex::new(HashSet::new()),
        }
    }

    pub(crate) fn global(&self) -> &TrafficCounter {
        &self.global
    }

    /// Aligns membership counters with the active generation's membership set.
    pub(crate) fn sync_memberships(&self, memberships: &[Membership]) {
        self.registry.sync(memberships);
        self.membership_admission
            .store(!memberships.is_empty(), Ordering::Release);
    }

    pub(crate) fn membership_stats(&self) -> Vec<MembershipTrafficStats> {
        self.registry.snapshot()
    }

    /// Scope for traffic that belongs to no membership: fallback camouflage,
    /// unauthenticated peers and self-test connections.
    pub(crate) fn unattributed(&self) -> TrafficScope {
        TrafficScope {
            global: self.global.clone(),
            membership: None,
        }
    }

    /// Scope for an authenticated credential on the given endpoint.
    ///
    /// Returns an unattributed scope when the identity is missing (a snapshot written
    /// by an older XP) or when the pair is not an active membership on this node.
    pub(crate) fn for_credential(&self, user_id: &str, endpoint_id: &str) -> TrafficScope {
        let membership = (!user_id.is_empty() && !endpoint_id.is_empty())
            .then(|| self.registry.get(user_id, endpoint_id))
            .flatten();
        TrafficScope {
            global: self.global.clone(),
            membership,
        }
    }

    /// Authorization scope for an authenticated credential.
    ///
    /// When the active snapshot declares memberships, an unknown
    /// `(user, endpoint)` pair is rejected: quota bans are expressed by omitting
    /// the membership from the snapshot. Legacy snapshots without membership
    /// identity keep the historical uuid-only rule and report the relay as
    /// unattributed.
    pub(crate) fn admit(&self, user_id: &str, endpoint_id: &str) -> Option<TrafficScope> {
        if self.membership_admission.load(Ordering::Acquire)
            && self.registry.get(user_id, endpoint_id).is_none()
        {
            return None;
        }
        Some(self.for_credential(user_id, endpoint_id))
    }

    /// Scope for an authenticated SS2022 session.
    ///
    /// The activation self-test authenticates with a real member credential but is
    /// not user traffic: the server sees its exact loopback peer and keeps those
    /// bytes in the process total only. Otherwise SS2022 uses the same
    /// membership-admission rule as VLESS.
    pub(crate) fn for_ss2022(
        &self,
        user_id: &str,
        endpoint_id: &str,
        peer: Option<SocketAddr>,
    ) -> Option<TrafficScope> {
        if peer.is_some_and(|peer| self.is_self_test_peer(peer)) {
            return Some(self.unattributed());
        }
        self.admit(user_id, endpoint_id)
    }

    fn is_self_test_peer(&self, peer: SocketAddr) -> bool {
        self.self_tests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&peer)
    }

    /// Marks the local address of a self-test connection before it sends its first
    /// SS2022 byte, so the accept handler can attribute it once the handshake ends.
    pub(crate) fn begin_self_test(&self, peer: SocketAddr) {
        self.self_tests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(peer);
    }

    pub(crate) fn end_self_test(&self, peer: SocketAddr) {
        self.self_tests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&peer);
    }
}

/// The counters one connection writes to.
#[derive(Clone)]
pub(crate) struct TrafficScope {
    global: Arc<TrafficCounter>,
    membership: Option<Arc<MembershipTrafficCounter>>,
}

impl TrafficScope {
    pub(crate) fn add_uplink(&self, bytes: u64) {
        self.global.add_uplink(bytes);
        if let Some(membership) = &self.membership {
            membership.add_uplink(bytes);
        }
    }

    pub(crate) fn add_downlink(&self, bytes: u64) {
        self.global.add_downlink(bytes);
        if let Some(membership) = &self.membership {
            membership.add_downlink(bytes);
        }
    }
}

/// Parses the credential list once per connection so both authorization and
/// attribution read the same mapping.
pub(crate) fn parse_credentials(users: &[UserSnapshot]) -> Vec<(Uuid, String)> {
    users
        .iter()
        .filter_map(|user| {
            uuid::Uuid::parse_str(&user.uuid)
                .ok()
                .map(|uuid| (uuid, user.user_id.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context_with(memberships: &[(&str, &str)]) -> TrafficContext {
        let context = TrafficContext::fresh();
        context.sync_memberships(
            &memberships
                .iter()
                .map(|(user, endpoint)| ((*user).to_string(), (*endpoint).to_string()))
                .collect::<Vec<_>>(),
        );
        context
    }

    fn totals(context: &TrafficContext, user: &str, endpoint: &str) -> (u64, u64) {
        context
            .membership_stats()
            .into_iter()
            .find(|stat| stat.user_id == user && stat.endpoint_id == endpoint)
            .map(|stat| (stat.uplink_total, stat.downlink_total))
            .expect("membership is tracked")
    }

    /// Attribution is the whole contract: a byte counted for the wrong membership
    /// silently charges the wrong user, and XP has no way to tell.
    #[test]
    fn authorized_bytes_go_to_that_membership_only() {
        let context = context_with(&[("user-a", "endpoint-a"), ("user-a", "endpoint-b")]);

        let first = context.for_credential("user-a", "endpoint-a");
        first.add_uplink(7);
        first.add_downlink(3);

        let second = context.for_credential("user-a", "endpoint-b");
        second.add_uplink(100);

        let plain = context.for_credential("user-b", "endpoint-a");
        plain.add_uplink(5);

        assert_eq!(totals(&context, "user-a", "endpoint-a"), (7, 3));
        assert_eq!(totals(&context, "user-a", "endpoint-b"), (100, 0));
        // One user on two endpoints must never be merged into a single row.
        let global = context.global().snapshot();
        assert_eq!(global.uplink_bytes, 112);
        assert_eq!(global.downlink_bytes, 3);
    }

    /// Fallback camouflage, unauthenticated peers and self-tests must stay out of
    /// every membership, or they inflate a real user's billable usage.
    #[test]
    fn unattributed_bytes_never_reach_a_membership() {
        let context = context_with(&[("user-a", "endpoint-a")]);
        let scope = context.unattributed();
        scope.add_uplink(4096);
        scope.add_downlink(4096);

        assert_eq!(totals(&context, "user-a", "endpoint-a"), (0, 0));
        let global = context.global().snapshot();
        assert_eq!(global.uplink_bytes, 4096);
        assert_eq!(global.downlink_bytes, 4096);
    }

    /// A snapshot written by an older XP carries no identity; the connection must
    /// still relay, it simply cannot be attributed.
    #[test]
    fn missing_identity_degrades_to_the_global_counter() {
        let context = context_with(&[("user-a", "endpoint-a")]);
        let scope = context.for_credential("", "");
        scope.add_uplink(9);
        assert_eq!(totals(&context, "user-a", "endpoint-a"), (0, 0));
        assert_eq!(context.global().snapshot().uplink_bytes, 9);
    }

    /// Activation replaces the member set: survivors keep their counters, removed
    /// members are dropped so memory stays bounded by the active generation.
    #[test]
    fn generation_sync_preserves_survivors_and_prunes_departed_members() {
        let context = context_with(&[("user-a", "endpoint-a"), ("user-b", "endpoint-a")]);
        context
            .for_credential("user-a", "endpoint-a")
            .add_uplink(50);
        context
            .for_credential("user-b", "endpoint-a")
            .add_uplink(70);

        context.sync_memberships(&[("user-a".to_string(), "endpoint-a".to_string())]);

        assert_eq!(totals(&context, "user-a", "endpoint-a"), (50, 0));
        assert!(
            context
                .membership_stats()
                .iter()
                .all(|stat| stat.user_id != "user-b")
        );
        // A removed member now relays as unattributed instead of resurrecting a row.
        context.for_credential("user-b", "endpoint-a").add_uplink(1);
        assert_eq!(context.membership_stats().len(), 1);
    }

    /// A membership omitted by XP must not be able to authenticate: this is how a
    /// quota ban reaches the native data plane.
    #[test]
    fn admission_requires_an_active_membership() {
        let context = context_with(&[("user-a", "endpoint-a")]);

        assert!(context.admit("user-a", "endpoint-a").is_some());
        assert!(context.admit("user-a", "endpoint-b").is_none());
        assert!(context.admit("user-b", "endpoint-a").is_none());
    }

    /// A snapshot written by an older XP carries no membership identity; it must
    /// keep relaying under the uuid-only rule instead of rejecting every user.
    #[test]
    fn legacy_snapshot_keeps_uuid_only_admission() {
        let context = TrafficContext::fresh();

        let scope = context
            .admit("user-a", "endpoint-a")
            .expect("legacy admission");
        scope.add_uplink(5);

        assert_eq!(context.global().snapshot().uplink_bytes, 5);
        assert!(context.membership_stats().is_empty());
    }

    /// Activation is the ban boundary: a dropped membership stops being admitted
    /// while the user's surviving membership keeps working.
    #[test]
    fn activation_drops_admission_for_removed_memberships_only() {
        let context = context_with(&[("user-a", "endpoint-a"), ("user-a", "endpoint-b")]);
        context.sync_memberships(&[("user-a".to_string(), "endpoint-b".to_string())]);

        assert!(context.admit("user-a", "endpoint-a").is_none());
        assert!(context.admit("user-a", "endpoint-b").is_some());
    }
}
