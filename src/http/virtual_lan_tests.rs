use axum::{
    Extension, Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use serde_json::json;
use tower::ServiceExt;

#[derive(Serialize)]
struct PeerPayload {
    user_id: String,
    public_key: String,
    name: &'static str,
}

#[derive(Serialize)]
struct RevokePayload {
    public_key: String,
}

use super::{
    tests::{
        body_json, leader_raft, req_authed, req_authed_json, test_config,
        test_geo_db_update_handle, test_store_init,
    },
    *,
};
use crate::{
    domain::{
        DomainError, Endpoint, EndpointKind, Node, NodeQuotaReset, User, UserPriorityTier,
        UserQuotaReset,
    },
    internal_auth::{InternalRoute, RequestContext, VerifiedRequest},
    state::{DesiredStateCommand, NodeUserEndpointMembership},
};

fn peer_key(fill: u8) -> String {
    URL_SAFE_NO_PAD.encode([fill; 32])
}

fn make_state(directory: &std::path::Path) -> AppState {
    let config = test_config(directory.to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        directory,
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    cluster.save(directory).unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(directory).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(directory).unwrap();
    let mesh_client = build_mesh_http_client(
        &cluster_ca_pem,
        &cluster.read_node_cert_pem(directory).unwrap(),
        &cluster.read_node_key_pem(directory).unwrap(),
    )
    .unwrap();
    let store = Arc::new(Mutex::new(
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap(),
    ));
    let raft = leader_raft(store.clone(), &cluster);
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_owned(),
        false,
    );
    AppState {
        started_at: std::time::Instant::now(),
        node_runtime: NodeRuntimeHandle::from_config(&config, cluster.node_id.clone()),
        node_history: NodeHistoryHandle::from_config(&config),
        node_egress_probe: NodeEgressProbeHandle::new_noop(cluster.node_id.clone(), store.clone()),
        resource_monitoring: ResourceMonitorHandle::start(directory, cluster.node_id.clone()),
        repository_replica: Arc::new(Mutex::new(
            RepositoryReplicaRuntime::load(HistoryStorage::open(directory)).unwrap(),
        )),
        repository_query_gate: Arc::new(Semaphore::new(1)),
        repository_summary_gate: Arc::new(Semaphore::new(1)),
        geo_db_update: test_geo_db_update_handle(&config, store.clone()),
        uptime: crate::uptime_runtime::UptimeHandle::load(directory).unwrap(),
        mihomo_resource_policy: Arc::new(MihomoResourcePolicy::load(directory).unwrap()),
        mihomo_resource_directory: Arc::new(mihomo_resources::ResourceDirectoryCache::new()),
        mesh_telemetry: MeshTelemetryHandle::load(directory).unwrap(),
        internal_idempotency: InternalIdempotencyLedger::load(directory).unwrap(),
        config: Arc::new(config),
        store,
        reconcile: ReconcileHandle::noop(),
        xray_health: XrayHealthHandle::new_unknown(),
        cloudflared_health: CloudflaredHealthHandle::new_with_status(
            crate::cloudflared_supervisor::CloudflaredStatus::Disabled,
        ),
        endpoint_probe,
        cluster: Arc::new(cluster),
        cluster_ca_pem: Arc::new(cluster_ca_pem),
        cluster_ca_key_pem: Arc::new(cluster_ca_key_pem),
        raft,
        raft_rpc: None,
        version_check_cache: Arc::new(Mutex::new(VersionCheckCache::default())),
        ops_github_repo: Arc::new("IvanLi-CN/xp".to_owned()),
        ops_github_api_base_url: Arc::new("https://api.github.com".to_owned()),
        ops_github_client: reqwest::Client::new(),
        mesh_client,
        status_events: StatusEventsHub::new(),
        reverse_relay: crate::reverse_relay::ReverseRelayRuntime::default(),
        admin_token_verifier: AdminTokenVerifier::default(),
        vlan_candidates: Arc::new(crate::vlan_candidates::VlanCandidateRegistry::default()),
        local_vlan_hub_eligible_override: None,
    }
}

fn router_with(state: AppState) -> Router {
    virtual_lan_routes::routes()
        .route(
            "/_internal/raft/prepare-virtual-lan-downgrade",
            post(virtual_lan_downgrade::prepare),
        )
        .layer(Extension(state))
}

async fn seed_user_and_hy2(state: &AppState) -> (String, String) {
    let mut store = state.store.lock().await;
    let node_id = state.cluster.node_id.clone();
    if let Some(node) = store.state_mut().nodes.get_mut(&node_id) {
        node.access_host = xp_test_fixtures::host_fixture513().to_owned();
    } else {
        let mut node = Node {
            node_id: xp_test_fixtures::label_node_a().to_owned(),
            node_name: xp_test_fixtures::label_node_a().to_owned(),
            access_host: xp_test_fixtures::host_fixture513().to_owned(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            quota_limit_bytes: 0,
            quota_reset: NodeQuotaReset::default(),
        };
        node.node_id.clone_from(&node_id);
        store.state_mut().nodes.insert(node_id.clone(), node);
    }
    let user_id = "user-alice".to_string();
    DesiredStateCommand::UpsertUser {
        user: User {
            user_id: user_id.clone(),
            display_name: "alice".into(),
            subscription_token: xp_test_fixtures::token_fixture512().to_owned(),
            credential_epoch: 0,
            priority_tier: UserPriorityTier::P2,
            quota_reset: UserQuotaReset::default(),
        },
    }
    .apply(store.state_mut())
    .unwrap();
    let meta = json!({
        "tls_mode": "self_signed",
        "cert_pem": "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----",
        "cert_pin_sha256": "0123456789abcdef".repeat(4)
    });
    let mut endpoint = Endpoint {
        endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
        node_id: xp_test_fixtures::label_node_a().to_owned(),
        tag: xp_test_fixtures::primary_endpoint_tag().to_owned(),
        kind: EndpointKind::Hysteria2,
        port: 8443,
        meta,
    };
    endpoint.node_id.clone_from(&node_id);
    store
        .state_mut()
        .endpoints
        .insert(endpoint.endpoint_id.clone(), endpoint);
    let mut membership = NodeUserEndpointMembership {
        node_id: xp_test_fixtures::label_node_a().to_owned(),
        user_id: user_id.clone(),
        endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
    };
    membership.node_id.clone_from(&node_id);
    store
        .state_mut()
        .node_user_endpoint_memberships
        .insert(membership);
    store.save().unwrap();
    (node_id, user_id)
}

#[tokio::test]
async fn hub_eligibility_and_structured_error_codes_flow_through_http() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = make_state(tmp.path());
    let (node_id, user_id) = seed_user_and_hy2(&state).await;

    state.local_vlan_hub_eligible_override = Some(false);
    let app = router_with(state.clone());
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans",
            json!({
                "vlan_id": "home",
                "name": "Home LAN",
                "virtual_ipv4_cidr": "100.64.10.0/29",
                "hub_node_id": node_id
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let err = body_json(res).await;
    assert_eq!(err["error"]["code"], "hub_node_not_eligible");

    state.local_vlan_hub_eligible_override = Some(true);
    let app = router_with(state.clone());
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans",
            json!({
                "vlan_id": "home",
                "name": "Home LAN",
                "virtual_ipv4_cidr": "100.64.10.0/29",
                "hub_node_id": node_id
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans/home/peers",
            serde_json::to_value(PeerPayload {
                user_id: user_id.clone(),
                public_key: peer_key(9),
                name: "macbook",
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/users/missing/vlan-candidates"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    state
        .vlan_candidates
        .record(&user_id, &peer_key(11), Some("router"), "0.2.0");
    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/users/{user_id}/vlan-candidates"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["observed_node_ids"], json!([node_id]));
    assert_eq!(body["partial"], false);

    let mut req: Request<Body> = req_authed_json(
        "POST",
        "/_internal/raft/prepare-virtual-lan-downgrade",
        json!({"apply": true, "yes": true}),
    );
    req.extensions_mut().insert(InternalSignatureAuth {
        verified: Some(VerifiedRequest {
            context: RequestContext::now(
                InternalRoute::MeshV2,
                state.cluster.cluster_id.clone(),
                state.cluster.node_id.clone(),
                state.cluster.node_id.clone(),
                "req-1",
            ),
            body_sha256: String::new(),
            canonical_sha256: String::new(),
            idempotency_sha256: String::new(),
        }),
    });
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let err = body_json(res).await;
    assert_eq!(err["error"]["code"], "virtual_lan_downgrade_not_ready");

    let res = app
        .oneshot(req_authed_json(
            "POST",
            &format!("/users/{user_id}/vlan-peers/revoke-key"),
            serde_json::to_value(RevokePayload {
                public_key: peer_key(9),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["revoked_peer_ids"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn candidate_fanout_reports_unreachable_remote_nodes() {
    let tmp = tempfile::tempdir().unwrap();
    let state = make_state(tmp.path());
    let (_, user_id) = seed_user_and_hy2(&state).await;
    let unreachable_id = xp_test_fixtures::label_node_unreachable();
    state.store.lock().await.state_mut().nodes.insert(
        unreachable_id.into(),
        Node {
            node_id: xp_test_fixtures::label_node_unreachable().to_owned(),
            node_name: xp_test_fixtures::label_node_unreachable().to_owned(),
            access_host: xp_test_fixtures::host_fixture516().to_owned(),
            api_base_url: xp_test_fixtures::url_loopback1().to_owned(),
            quota_limit_bytes: 0,
            quota_reset: NodeQuotaReset::default(),
        },
    );
    state
        .vlan_candidates
        .record(&user_id, &peer_key(12), Some("laptop"), "0.2.0");
    let app = router_with(state);
    let res = app
        .oneshot(req_authed("GET", "/virtual-lans/candidates"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["partial"], true);
    assert_eq!(body["unreachable_nodes"], json!([unreachable_id]));
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn unreachable_remote_hub_ignores_fresh_persisted_capability_report() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = make_state(tmp.path());
    state.local_vlan_hub_eligible_override = Some(true);
    let _ = seed_user_and_hy2(&state).await;
    {
        let mut store = state.store.lock().await;
        store.state_mut().nodes.insert(
            xp_test_fixtures::label_node_remote().to_owned(),
            Node {
                node_id: xp_test_fixtures::label_node_remote().to_owned(),
                node_name: xp_test_fixtures::label_node_remote().to_owned(),
                access_host: xp_test_fixtures::host_fixture516().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback1().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        store.state_mut().node_capability_reports.insert(
            "node-remote".into(),
            crate::capability_evidence::NodeCapabilityReport::new(
                "0.2.0",
                vec!["admin.virtual-lan-v1".into(), "ingress.vlan-hub-v1".into()],
                chrono::Utc::now().to_rfc3339(),
            ),
        );
    }
    let app = router_with(state);
    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans",
            json!({
                "vlan_id": "remote-vlan",
                "name": "Remote LAN",
                "virtual_ipv4_cidr": "100.64.30.0/29",
                "hub_node_id": "node-remote"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let err = body_json(res).await;
    assert_eq!(err["error"]["code"], "hub_node_not_eligible");
}

#[tokio::test]
async fn vlan_crud_patch_and_missing_delete_return_expected_statuses() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = make_state(tmp.path());
    let (node_id, user_id) = seed_user_and_hy2(&state).await;
    state.local_vlan_hub_eligible_override = Some(true);
    let app = router_with(state);

    let res = app
        .clone()
        .oneshot(req_authed("DELETE", "/virtual-lans/missing"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans",
            json!({
                "vlan_id": "home",
                "name": "Home",
                "virtual_ipv4_cidr": "100.64.10.0/29",
                "hub_node_id": node_id
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(req_authed("DELETE", "/virtual-lans/home/peers/missing"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans/home/peers",
            serde_json::to_value(PeerPayload {
                user_id,
                public_key: peer_key(15),
                name: "desktop",
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let peer_id = body_json(res).await["peer"]["peer_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            "/virtual-lans/home",
            json!({"name": "Home Renamed", "payload_mtu": 1400}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["vlan"]["name"], "Home Renamed");

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/virtual-lans/home/peers/{peer_id}"),
            json!({"name": "desktop-2"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["peer"]["name"], "desktop-2");

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/virtual-lans"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["items"][0]["peer_count"], 1);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/virtual-lans/home"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["peers"].as_array().unwrap().len(), 1);

    let res = app
        .clone()
        .oneshot(req_authed(
            "DELETE",
            &format!("/virtual-lans/home/peers/{peer_id}"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req_authed("DELETE", "/virtual-lans/home"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[test]
fn structured_domain_error_codes_match_api_error_mapping() {
    let cases = [
        (
            DomainError::VirtualLanHubAssigned {
                node_id: xp_test_fixtures::label_node1().to_owned(),
                vlan_id: "v1".into(),
            },
            StatusCode::CONFLICT,
            "virtual_lan_hub_assigned",
        ),
        (
            DomainError::UserMissingHubMembership {
                user_id: "u1".into(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
            },
            StatusCode::CONFLICT,
            "user_missing_hub_membership",
        ),
        (
            DomainError::PeerKeyOwnedByOtherUser {
                public_key: peer_key(1),
                owner_user_id: "u2".into(),
            },
            StatusCode::CONFLICT,
            "peer_key_owned_by_other_user",
        ),
        (
            DomainError::VirtualCidrOverlap {
                reason: "overlap".into(),
            },
            StatusCode::CONFLICT,
            "virtual_cidr_overlap",
        ),
        (
            DomainError::SubnetFamilyMismatch {
                reason: "mismatch".into(),
            },
            StatusCode::BAD_REQUEST,
            "subnet_family_mismatch",
        ),
    ];
    for (err, status, code) in cases {
        assert_eq!(err.structured_http_error(), Some((status.as_u16(), code)));
        let api_err = ApiError::from(StoreError::Domain(err));
        assert_eq!(api_err.status, status);
        assert_eq!(api_err.code, code);
    }
}

#[tokio::test]
async fn hub_assigned_node_can_update_quota_policy_node_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let mut state = make_state(tmp.path());
    let (node_id, _user_id) = seed_user_and_hy2(&state).await;
    state.local_vlan_hub_eligible_override = Some(true);
    let app = virtual_lan_routes::routes()
        .route(
            "/api/admin/quota-policy/nodes/{node_id}/policy",
            axum::routing::put(admin_put_quota_policy_node_policy),
        )
        .layer(Extension(state));

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/virtual-lans",
            json!({
                "vlan_id": "home",
                "name": "Home",
                "virtual_ipv4_cidr": "100.64.10.0/29",
                "hub_node_id": node_id
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/quota-policy/nodes/{node_id}/policy"),
            json!({ "inherit_global": false }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["node_id"], node_id);
    assert_eq!(body["inherit_global"], false);
}
