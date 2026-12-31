//! Xray ownership of local endpoints during reconcile.
//!
//! The single predicate lives in [`crate::native_proxy_supervisor::is_native_endpoint`]; this
//! module only turns it into the two questions reconcile asks: which local endpoints Xray may
//! touch, and whether any pending work still belongs to an Xray process.

use std::collections::{BTreeMap, BTreeSet};

use super::{Endpoint, PendingBatch, is_native_endpoint};

#[derive(Debug, Default)]
pub(super) struct NativeVlanState {
    pub(super) cluster_id: String,
    pub(super) virtual_lans: Vec<crate::domain::VirtualLan>,
    pub(super) virtual_lan_peers: Vec<crate::domain::VirtualLanPeer>,
}

impl NativeVlanState {
    pub(super) fn from_store(config: &super::Config, store: &super::JsonSnapshotStore) -> Self {
        Self {
            cluster_id: super::node::resolve_local_cluster_id(config),
            virtual_lans: store.list_virtual_lans(),
            virtual_lan_peers: store.list_virtual_lan_peers(),
        }
    }

    pub(super) async fn publish(
        &self,
        local_node_id: &str,
        snapshot: &super::Snapshot,
        cluster_ca_key_pem: &str,
        canary: &crate::native_proxy_supervisor::ManagedTlsFallback,
    ) {
        crate::native_proxy_supervisor::publish_reconciled_snapshot(
            local_node_id,
            &snapshot.endpoints,
            &snapshot.users_by_id,
            &super::effective::effective_memberships(
                &snapshot.memberships,
                &snapshot.quota_banned_membership_keys,
            ),
            cluster_ca_key_pem,
            Some(canary),
            crate::native_proxy_supervisor::VirtualLanSnapshotInput {
                cluster_id: &self.cluster_id,
                virtual_lans: &self.virtual_lans,
                virtual_lan_peers: &self.virtual_lan_peers,
            },
        )
        .await;
    }
}

/// Local endpoint ids that a running Xray process may serve.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct LocalXrayEndpoints {
    pub(super) all: BTreeSet<String>,
    pub(super) vless: BTreeSet<String>,
}

pub(super) fn local_xray_endpoints(
    endpoints: &[Endpoint],
    local_node_id: &str,
    native_runtime_selected: bool,
) -> LocalXrayEndpoints {
    let owned = endpoints
        .iter()
        .filter(|endpoint| {
            endpoint.node_id == local_node_id
                && !is_native_endpoint(endpoint, native_runtime_selected)
        })
        .collect::<Vec<_>>();
    LocalXrayEndpoints {
        all: owned.iter().map(|e| e.endpoint_id.clone()).collect(),
        vless: owned
            .iter()
            .filter(|e| e.kind == super::EndpointKind::VlessRealityVisionTcp)
            .map(|e| e.endpoint_id.clone())
            .collect(),
    }
}

/// Pending reconcile work that a local Xray process could still own.
///
/// A node whose local endpoints are all native-owned skips `xray::connect` entirely instead of
/// failing every cycle against a data plane the runtime has stopped.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct XrayLocalWork {
    pub(super) endpoints: bool,
    pub(super) rebuilds: bool,
    pub(super) remove_inbounds: bool,
    pub(super) remove_users: bool,
}

impl XrayLocalWork {
    pub(super) fn for_local_node(
        endpoints_by_id: &BTreeMap<String, Endpoint>,
        endpoint_by_tag: &BTreeMap<String, Endpoint>,
        local_node_id: &str,
        pending: &PendingBatch,
        native_runtime_selected: bool,
    ) -> Self {
        let is_xray_owned_local = |endpoint: &Endpoint| {
            endpoint.node_id == local_node_id
                && !is_native_endpoint(endpoint, native_runtime_selected)
        };
        let tag_is_xray_owned = |tag: &str| match endpoint_by_tag.get(tag) {
            // Without a matching endpoint only an Xray runtime can still own the inbound; a
            // native node has no Xray process to remove it from.
            None => !native_runtime_selected,
            Some(endpoint) => is_xray_owned_local(endpoint),
        };
        Self {
            endpoints: endpoints_by_id.values().any(is_xray_owned_local),
            rebuilds: pending.rebuild_inbounds.iter().any(|endpoint_id| {
                endpoints_by_id
                    .get(endpoint_id)
                    .is_some_and(is_xray_owned_local)
            }),
            remove_inbounds: pending
                .remove_inbounds
                .iter()
                .any(|tag| tag_is_xray_owned(tag)),
            remove_users: pending
                .remove_users
                .iter()
                .any(|(tag, _)| tag_is_xray_owned(tag)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ss_only_endpoint() -> Endpoint {
        let kind = super::super::EndpointKind::Ss2022_2022Blake3Aes128Gcm;
        let meta = match kind {
            super::super::EndpointKind::VlessRealityVisionTcp => serde_json::json!({
                "reality": xp_test_fixtures::endpoint_reality(),
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
                "transport": "xhttp",
                "ingress_owner": "native"
            }),
            super::super::EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
                xp_test_fixtures::endpoint_ss_meta().clone()
            }
            super::super::EndpointKind::Hysteria2 => serde_json::json!({}),
        };
        Endpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
            node_id: xp_test_fixtures::primary_node_id().into(),
            tag: xp_test_fixtures::primary_endpoint_tag().into(),
            kind,
            port: 443,
            meta,
        }
    }

    fn ss_only_node() -> Vec<Endpoint> {
        vec![ss_only_endpoint()]
    }

    fn required(work: &XrayLocalWork) -> bool {
        super::super::reverse::xray_reconciliation_required(
            work.endpoints,
            work.rebuilds,
            work.remove_inbounds,
            work.remove_users,
            false,
            false,
            false,
        )
    }

    #[test]
    fn an_ss_only_native_node_needs_no_xray_connection() {
        let endpoints = ss_only_node();
        let by_id = endpoints
            .iter()
            .map(|e| (e.endpoint_id.clone(), e.clone()))
            .collect::<BTreeMap<_, _>>();
        let by_tag = endpoints
            .iter()
            .map(|e| (e.tag.clone(), e.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut pending = PendingBatch::default();
        pending
            .rebuild_inbounds
            .insert(xp_test_fixtures::primary_endpoint_id().into());
        pending
            .remove_inbounds
            .insert(xp_test_fixtures::primary_endpoint_tag().into());
        pending.remove_users.insert((
            xp_test_fixtures::primary_endpoint_tag().into(),
            "user@ss".into(),
        ));
        let work = XrayLocalWork::for_local_node(
            &by_id,
            &by_tag,
            xp_test_fixtures::primary_node_id(),
            &pending,
            true,
        );
        assert_eq!(work, XrayLocalWork::default());
        assert!(!required(&work));
        let ids = local_xray_endpoints(&endpoints, xp_test_fixtures::primary_node_id(), true);
        assert_eq!(ids, LocalXrayEndpoints::default());
    }

    #[test]
    fn ss2022_on_an_xray_node_still_reconciles_through_xray() {
        let endpoints = ss_only_node();
        let by_id = endpoints
            .iter()
            .map(|e| (e.endpoint_id.clone(), e.clone()))
            .collect::<BTreeMap<_, _>>();
        let by_tag = endpoints
            .iter()
            .map(|e| (e.tag.clone(), e.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut pending = PendingBatch::default();
        pending
            .rebuild_inbounds
            .insert(xp_test_fixtures::primary_endpoint_id().into());
        let work = XrayLocalWork::for_local_node(
            &by_id,
            &by_tag,
            xp_test_fixtures::primary_node_id(),
            &pending,
            false,
        );
        assert!(work.endpoints);
        assert!(work.rebuilds);
        assert!(required(&work));
        let ids = local_xray_endpoints(&endpoints, xp_test_fixtures::primary_node_id(), false);
        assert_eq!(
            ids.all,
            BTreeSet::from([xp_test_fixtures::primary_endpoint_id().to_string()])
        );
        assert!(ids.vless.is_empty());
    }

    #[test]
    fn unknown_tags_follow_the_selected_runtime() {
        let pending = PendingBatch {
            remove_inbounds: BTreeSet::from(["gone".to_string()]),
            ..Default::default()
        };
        let by_id = BTreeMap::new();
        let by_tag = BTreeMap::new();
        let native = XrayLocalWork::for_local_node(
            &by_id,
            &by_tag,
            xp_test_fixtures::primary_node_id(),
            &pending,
            true,
        );
        assert!(!native.remove_inbounds);
        let xray = XrayLocalWork::for_local_node(
            &by_id,
            &by_tag,
            xp_test_fixtures::primary_node_id(),
            &pending,
            false,
        );
        assert!(xray.remove_inbounds);
    }
}
