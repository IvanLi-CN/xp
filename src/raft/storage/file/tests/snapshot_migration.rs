use super::*;
use crate::{
    domain::{
        Endpoint, EndpointKind, Node, NodeQuotaReset, QuotaResetSource, User, UserQuotaReset,
    },
    state::UserNodeQuotaConfig,
};

#[tokio::test]
async fn persisted_snapshot_meta_keeps_legacy_snapshot_id_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let reconcile = ReconcileHandle::noop();
    let store = JsonSnapshotStore::load_or_init(test_store_init(tmp.path())).unwrap();
    let store = Arc::new(Mutex::new(store));
    let mut state_machine = FileStateMachine::open(tmp.path(), store, reconcile)
        .await
        .unwrap();
    apply_entries(
        &mut state_machine,
        vec![build_entry(
            DesiredStateCommand::CompatNoop {
                note: "snapshot-meta".to_owned(),
            },
            1,
        )],
    )
    .await
    .unwrap();
    let snapshot = state_machine
        .get_snapshot_builder()
        .await
        .build_snapshot()
        .await
        .unwrap();
    let paths = StorePaths::new(tmp.path());
    let expected = super::legacy_mesh::snapshot_identity(&snapshot.meta);
    let raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&paths.snapshot_meta_json).unwrap()).unwrap();
    assert_eq!(raw["snapshot_id"], expected);
    let legacy: openraft_legacy::network_v1::SnapshotMeta<TypeConfig> =
        serde_json::from_value(raw).unwrap();
    assert_eq!(legacy.snapshot_id, expected);
    assert_eq!(legacy.into_meta(), snapshot.meta);
    let payload: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&paths.snapshot_data_json).unwrap()).unwrap();
    assert_eq!(payload["snapshot_id"], expected);
}

#[tokio::test]
async fn install_snapshot_migrates_legacy_grants_state_to_v10() {
    let tmp = tempfile::tempdir().unwrap();
    let reconcile = ReconcileHandle::noop();
    let store = JsonSnapshotStore::load_or_init(test_store_init(tmp.path())).unwrap();
    let store = Arc::new(Mutex::new(store));
    let mut state_machine = FileStateMachine::open(tmp.path(), store.clone(), reconcile)
        .await
        .unwrap();

    let node = Node {
        node_id: xp_test_fixtures::label_node1().to_owned(),
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: xp_test_fixtures::host_fixture465().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    let endpoint = Endpoint {
        endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
        node_id: xp_test_fixtures::label_node1().to_owned(),
        tag: xp_test_fixtures::endpoint_tag_fixture480().to_owned(),
        kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
        port: 8388,
        meta: json!({}),
    };
    let user = User {
        user_id: "user_1".to_string(),
        display_name: "alice".to_string(),
        subscription_token: xp_test_fixtures::label_sub1().to_owned(),
        credential_epoch: 0,
        priority_tier: Default::default(),
        quota_reset: UserQuotaReset::default(),
    };

    let legacy_snapshot = json!({
        "state": {
            "schema_version": 9,
            "nodes": {
                node.node_id.clone(): node,
            },
            "endpoints": {
                endpoint.endpoint_id.clone(): endpoint,
            },
            "users": {
                user.user_id.clone(): user,
            },
            "grants": {
                "grant_1": {
                    "grant_id": "grant_1",
                    "user_id": "user_1",
                    "endpoint_id": "endpoint_1",
                    "enabled": true,
                },
            },
            "user_node_quotas": {
                "user_1": {
                    "node_1": UserNodeQuotaConfig {
                        quota_limit_bytes: Some(100 * 1024 * 1024 * 1024),
                        quota_reset_source: QuotaResetSource::User,
                    }
                }
            }
        }
    });

    let bytes = serde_json::to_vec_pretty(&legacy_snapshot).unwrap();
    let meta = SnapshotMeta {
        last_log_id: None,
        last_membership: StoredMembership::default(),
    };

    state_machine
        .install_snapshot(&meta, std::io::Cursor::new(bytes))
        .await
        .unwrap();

    let store = store.lock().await;
    assert_eq!(store.state().schema_version, crate::state::SCHEMA_VERSION);
    assert!(store.state().user_node_quotas.is_empty());
    assert!(
        store
            .state()
            .node_user_endpoint_memberships
            .iter()
            .any(|m| m.user_id == "user_1"
                && m.endpoint_id == "endpoint_1"
                && m.node_id == "node_1")
    );
}

#[tokio::test]
async fn install_snapshot_blocks_reverse_mesh_schema_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let reconcile = ReconcileHandle::noop();
    let store = JsonSnapshotStore::load_or_init(test_store_init(tmp.path())).unwrap();
    let store = Arc::new(Mutex::new(store));
    {
        let mut guard = store.lock().await;
        guard.state_mut().reverse_mesh_epoch = 7;
    }
    let mut state_machine = FileStateMachine::open(tmp.path(), store.clone(), reconcile)
        .await
        .unwrap();
    let mut old_state = store.lock().await.state().clone();
    old_state.schema_version = crate::state::SCHEMA_VERSION - 1;
    old_state.reverse_mesh_epoch = 0;
    let bytes = serde_json::to_vec(&json!({ "state": old_state })).unwrap();
    let meta = SnapshotMeta {
        last_log_id: None,
        last_membership: StoredMembership::default(),
    };

    let error = state_machine
        .install_snapshot(&meta, std::io::Cursor::new(bytes))
        .await
        .expect_err("old schema must not replace an active reverse epoch");
    assert!(error.to_string().contains("schema rollback is blocked"));
}
