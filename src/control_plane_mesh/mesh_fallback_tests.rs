use super::peer_target_tests::{
    primary_reverse_target, reverse_assignment, reverse_route, secondary_reverse_target,
    spawn_reverse_relay_counter, spawn_signed_public,
};
use super::*;
use axum::{Router, http::StatusCode};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

impl MeshAwareHttpClient {
    pub(crate) async fn open_public_circuit_for_test(&self, peer_id: &str) {
        let _ = self.circuits.record_public_failure(peer_id).await;
    }
}

#[test]
fn direct_mesh_requires_a_fresh_verified_receipt() {
    let mut peer = primary_reverse_target(None, "https://public.example".to_owned());
    peer.mesh_base_url = Some("https://mesh.example".to_owned());
    assert!(direct_mesh_is_eligible(
        &peer,
        true,
        DirectValidationState::Verified
    ));
    assert!(!direct_mesh_is_eligible(
        &peer,
        true,
        DirectValidationState::TransportFailed
    ));
    assert!(!direct_mesh_is_eligible(
        &peer,
        true,
        DirectValidationState::ConfiguredUnverified
    ));
}

#[tokio::test]
async fn capability_probe_rechecks_public_fallback_after_gate_closes() {
    let ca = crate::cluster_identity::generate_cluster_ca(xp_test_fixtures::cluster_fixture53())
        .expect("cluster CA");
    let (public_base_url, public_requests, public_task) =
        spawn_signed_public(&ca.key_pem, &ca.cert_pem).await;
    let peer = primary_reverse_target(None, public_base_url);
    let gate = Arc::new(AtomicBool::new(true));
    let observed = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let client =
        MeshAwareHttpClient::from_transport_clients(reqwest::Client::new(), reqwest::Client::new())
            .with_mesh_gate(gate.clone())
            .with_mesh_observation_pause(observed.clone(), release.clone());
    let request = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .send_peer_request_allowing_legacy_not_found(
                    &peer,
                    MeshRequest {
                        method: reqwest::Method::GET,
                        path_and_query: LEGACY_CAPABILITIES_PROBE_PATH.to_string(),
                        content_type: None,
                        body: Vec::new(),
                        total_budget: Duration::from_secs(1),
                        allow_ambiguous_fallback: false,
                        request_id: "capability-gate-close-race".to_string(),
                        route: InternalRoute::MeshV2,
                        cluster_id: xp_test_fixtures::cluster_fixture53().to_string(),
                        sender_id: xp_test_fixtures::primary_node_id().to_string(),
                        updates_active_path: true,
                    },
                    &ca.key_pem,
                    &ca.cert_pem,
                )
                .await
        }
    });
    observed.notified().await;
    gate.store(false, Ordering::Release);
    release.notify_one();

    let result = request.await.expect("capability probe task should finish");
    assert!(result.is_ok(), "public fallback should recover the probe");
    assert_eq!(public_requests.load(Ordering::SeqCst), 1);
    public_task.abort();
}

#[tokio::test]
async fn legacy_raft_pre_vote_accepts_unsigned_404_without_protocol_failure() {
    let ca = crate::cluster_identity::generate_cluster_ca(xp_test_fixtures::cluster_fixture53())
        .expect("cluster CA");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("legacy listener");
    let address = listener.local_addr().expect("legacy address");
    let task = tokio::spawn(async move {
        let app = Router::new().fallback(|| async { StatusCode::NOT_FOUND });
        let _ = axum::serve(listener, app).await;
    });
    let peer = primary_reverse_target(None, format!("http://{address}"));
    let client =
        MeshAwareHttpClient::from_transport_clients(reqwest::Client::new(), reqwest::Client::new());
    let request = |path: &str| MeshRequest {
        method: reqwest::Method::POST,
        path_and_query: path.to_string(),
        content_type: Some("application/json".to_string()),
        body: b"{}".to_vec(),
        total_budget: Duration::from_secs(1),
        allow_ambiguous_fallback: true,
        request_id: format!("legacy-{path}"),
        route: InternalRoute::MeshV2,
        cluster_id: xp_test_fixtures::cluster_fixture53().to_string(),
        sender_id: xp_test_fixtures::primary_node_id().to_string(),
        updates_active_path: true,
    };

    for path in ["/raft/pre-vote", "/raft/transfer-leader"] {
        let result = client
            .send_raft_rpc_request_allowing_legacy_not_found(
                &peer,
                request(path),
                &ca.key_pem,
                &ca.cert_pem,
            )
            .await
            .unwrap_or_else(|error| panic!("legacy {path} 404 must not fail: {error}"));
        assert!(matches!(result, LegacyRaftRpcResponse::LegacyRouteNotFound));
    }

    let error = client
        .send_raft_rpc_request_allowing_legacy_not_found(
            &peer,
            request("/raft/vote"),
            &ca.key_pem,
            &ca.cert_pem,
        )
        .await
        .expect_err("legacy-404 policy must stay limited to new Raft routes");
    assert!(matches!(error, MeshRequestError::Protocol(_)));
    task.abort();
}

async fn spawn_unsigned_404_h2() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("legacy h2 listener");
    let address = listener.local_addr().expect("legacy h2 address");
    let requests = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn({
        let requests = requests.clone();
        async move {
            while let Ok((stream, _)) = listener.accept().await {
                let requests = requests.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |_req: hyper::Request<hyper::body::Incoming>| {
                        let requests = requests.clone();
                        async move {
                            requests.fetch_add(1, Ordering::SeqCst);
                            Ok::<_, std::convert::Infallible>(
                                hyper::Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(axum::body::Body::empty())
                                    .expect("legacy h2 response"),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    });
    (format!("http://{address}"), requests, task)
}

#[tokio::test]
async fn signed_mesh_raft_legacy_404_is_limited_to_new_routes() {
    let ca = crate::cluster_identity::generate_cluster_ca(xp_test_fixtures::cluster_fixture53())
        .expect("cluster CA");
    let (mesh_base_url, mesh_requests, mesh_task) = spawn_unsigned_404_h2().await;
    let peer = primary_reverse_target(Some(mesh_base_url), "http://127.0.0.1:1".to_owned());
    let mesh_client = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .expect("h2 mesh client");
    let client = MeshAwareHttpClient::from_transport_clients(mesh_client, reqwest::Client::new());
    let request = |path: &str| MeshRequest {
        method: reqwest::Method::POST,
        path_and_query: path.to_string(),
        content_type: Some("application/json".to_string()),
        body: b"{}".to_vec(),
        total_budget: Duration::from_secs(1),
        allow_ambiguous_fallback: true,
        request_id: format!("signed-mesh-legacy-{path}"),
        route: InternalRoute::MeshV2,
        cluster_id: xp_test_fixtures::cluster_fixture53().to_string(),
        sender_id: xp_test_fixtures::primary_node_id().to_string(),
        updates_active_path: true,
    };

    for path in ["/raft/pre-vote", "/raft/transfer-leader"] {
        let result = client
            .send_raft_rpc_request_allowing_legacy_not_found(
                &peer,
                request(path),
                &ca.key_pem,
                &ca.cert_pem,
            )
            .await
            .unwrap_or_else(|error| panic!("signed Mesh {path} 404 must not fail: {error}"));
        assert!(matches!(result, LegacyRaftRpcResponse::LegacyRouteNotFound));
    }
    assert_eq!(mesh_requests.load(Ordering::SeqCst), 2);

    let error = client
        .send_raft_rpc_request_allowing_legacy_not_found(
            &peer,
            request("/raft/vote"),
            &ca.key_pem,
            &ca.cert_pem,
        )
        .await
        .expect_err("signed Mesh legacy-404 policy must stay limited to new Raft routes");
    assert!(matches!(error, MeshRequestError::Protocol(_)));
    assert_eq!(mesh_requests.load(Ordering::SeqCst), 2);
    mesh_task.abort();
}

#[tokio::test]
async fn non_mesh_capability_probe_bypasses_reverse_assignment() {
    let (reverse_base_url, reverse_requests, reverse_task) = spawn_reverse_relay_counter().await;
    let ca = crate::cluster_identity::generate_cluster_ca(xp_test_fixtures::cluster_fixture53())
        .expect("cluster CA");
    let (public_base_url, public_requests, public_task) =
        spawn_signed_public(&ca.key_pem, &ca.cert_pem).await;
    let node = Node {
        node_id: xp_test_fixtures::primary_node_id().to_owned(),
        node_name: xp_test_fixtures::primary_node_name().to_owned(),
        access_host: xp_test_fixtures::primary_host().to_owned(),
        api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: Default::default(),
    };
    let mut peer = peer_target_from_node(&node, &[]);
    peer.public_base_url = public_base_url;
    let rendezvous = secondary_reverse_target(None, reverse_base_url);
    let client =
        MeshAwareHttpClient::from_transport_clients(reqwest::Client::new(), reqwest::Client::new());
    client
        .set_reverse_route(
            peer.node_id.clone(),
            reverse_route(rendezvous, None, reverse_assignment()),
        )
        .await;

    let result = client
        .send_peer_request_allowing_legacy_not_found(
            &peer,
            MeshRequest {
                method: reqwest::Method::GET,
                path_and_query: "/api/admin/_internal/capabilities".to_string(),
                content_type: None,
                body: Vec::new(),
                total_budget: Duration::from_secs(1),
                allow_ambiguous_fallback: false,
                request_id: "non-mesh-capability-public-only".to_string(),
                route: InternalRoute::MeshV2,
                cluster_id: xp_test_fixtures::cluster_fixture53().to_string(),
                sender_id: xp_test_fixtures::primary_node_id().to_string(),
                updates_active_path: true,
            },
            &ca.key_pem,
            &ca.cert_pem,
        )
        .await;

    assert!(result.is_ok(), "public capability probe should succeed");
    assert_eq!(reverse_requests.load(Ordering::SeqCst), 0);
    assert_eq!(public_requests.load(Ordering::SeqCst), 1);
    reverse_task.abort();
    public_task.abort();
}

#[tokio::test]
async fn native_reverse_is_not_attempted_before_public_fallback() {
    let (reverse_base_url, reverse_requests, reverse_task) = spawn_reverse_relay_counter().await;
    let ca = crate::cluster_identity::generate_cluster_ca(xp_test_fixtures::cluster_fixture53())
        .expect("cluster CA");
    let (public_base_url, public_requests, public_task) =
        spawn_signed_public(&ca.key_pem, &ca.cert_pem).await;
    let peer = primary_reverse_target(None, public_base_url);
    let reverse_gate = Arc::new(AtomicBool::new(false));
    let client =
        MeshAwareHttpClient::from_transport_clients(reqwest::Client::new(), reqwest::Client::new())
            .with_reverse_gate(reverse_gate);
    client
        .set_reverse_route(
            peer.node_id.clone(),
            reverse_route(
                secondary_reverse_target(None, reverse_base_url),
                None,
                reverse_assignment(),
            ),
        )
        .await;

    let result = client
        .send_peer_request(
            &peer,
            MeshRequest {
                method: reqwest::Method::GET,
                path_and_query: "/api/admin/_internal/mesh/health".to_string(),
                content_type: None,
                body: Vec::new(),
                total_budget: Duration::from_secs(1),
                allow_ambiguous_fallback: true,
                request_id: xp_test_fixtures::primary_node_id().to_owned(),
                route: InternalRoute::HealthV2,
                cluster_id: xp_test_fixtures::cluster_fixture53().to_owned(),
                sender_id: xp_test_fixtures::tertiary_node_id().to_owned(),
                updates_active_path: true,
            },
            &ca.key_pem,
            &ca.cert_pem,
        )
        .await;

    assert!(result.is_ok(), "public fallback should be used directly");
    assert_eq!(reverse_requests.load(Ordering::SeqCst), 0);
    assert_eq!(public_requests.load(Ordering::SeqCst), 1);
    reverse_task.abort();
    public_task.abort();
}
