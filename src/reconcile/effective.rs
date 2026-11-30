//! The node's Effective Membership set.

use std::collections::BTreeSet;

use crate::state::{NodeUserEndpointMembership, membership_key};

/// Memberships the data plane is currently authorized to accept.
///
/// A quota ban is expressed by absence: the native snapshot must not name the
/// membership, or `xp-proxy` would keep accepting it. This also removes the user
/// from the published credential list when no effective membership remains.
pub(crate) fn effective_memberships(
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

/// Effective Membership set read directly from the store.
///
/// Startup publishes before the first reconcile, so it must apply the same
/// quota-ban filter instead of republishing a banned membership.
pub fn effective_memberships_for_store(
    store: &crate::state::JsonSnapshotStore,
    memberships: &[NodeUserEndpointMembership],
) -> Vec<NodeUserEndpointMembership> {
    let banned = memberships
        .iter()
        .map(|membership| membership_key(&membership.user_id, &membership.endpoint_id))
        .filter(|key| {
            store
                .get_membership_usage(key)
                .is_some_and(|usage| usage.quota_banned)
        })
        .collect::<BTreeSet<_>>();
    effective_memberships(memberships, &banned)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::state::StoreInit;

    fn store_with_banned_membership(
        banned: bool,
    ) -> (tempfile::TempDir, crate::state::JsonSnapshotStore) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::state::JsonSnapshotStore::load_or_init(StoreInit {
            data_dir: tmp.path().to_path_buf(),
            bootstrap_node_id: None,
            bootstrap_node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
            bootstrap_access_host: xp_test_fixtures::label_empty().to_owned(),
            bootstrap_api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        })
        .unwrap();
        if banned {
            store
                .set_quota_banned(&membership_key("alice", "endpoint-a"), "now".to_string())
                .unwrap();
        }
        (tmp, store)
    }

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

    #[test]
    fn store_filter_drops_quota_banned_pair() {
        let (_tmp, store) = store_with_banned_membership(true);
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
        ];

        let effective = effective_memberships_for_store(&store, &memberships);

        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].endpoint_id, "endpoint-b");
    }

    #[test]
    fn store_filter_keeps_memberships_without_a_ban() {
        let (_tmp, store) = store_with_banned_membership(false);
        let memberships = vec![NodeUserEndpointMembership {
            user_id: "alice".to_string(),
            node_id: "node".to_string(),
            endpoint_id: "endpoint-a".to_string(),
        }];

        assert_eq!(
            effective_memberships_for_store(&store, &memberships).len(),
            1
        );
    }
}
