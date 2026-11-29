//! The node's Effective Membership set.

use std::collections::BTreeSet;

use crate::state::{NodeUserEndpointMembership, membership_key};

/// Memberships the data plane is currently authorized to accept.
///
/// A quota ban is expressed by absence: the native snapshot must not name the
/// membership, or `xp-proxy` would keep accepting it. This also removes the user
/// from the published credential list when no effective membership remains.
pub(super) fn effective_memberships(
    memberships: &[NodeUserEndpointMembership],
    quota_banned_membership_keys: &BTreeSet<String>,
) -> Vec<NodeUserEndpointMembership> {
    memberships
        .iter()
        .filter(|membership| {
            !quota_banned_membership_keys.contains(&membership_key(
                &membership.user_id,
                &membership.endpoint_id,
            ))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_quota_banned_pairs_only() {
        let memberships = vec![
            NodeUserEndpointMembership {
                user_id: "alice".to_string(),
                node_id: "node".to_string(),
                endpoint_id: "endpoint-a".to_string(),
            },
            NodeUserEndpointMembership {
                user_id: "alice".to_string(),
                node_id: "node".to_string(),
                endpoint_id: "endpoint-b".to_string(),
            },
            NodeUserEndpointMembership {
                user_id: "bob".to_string(),
                node_id: "node".to_string(),
                endpoint_id: "endpoint-a".to_string(),
            },
        ];
        let banned = BTreeSet::from([membership_key("alice", "endpoint-a")]);

        let effective = effective_memberships(&memberships, &banned);

        assert_eq!(effective.len(), 2);
        assert_eq!(effective[0].user_id, "alice");
        assert_eq!(effective[0].endpoint_id, "endpoint-b");
        assert_eq!(effective[1].user_id, "bob");
    }
}
