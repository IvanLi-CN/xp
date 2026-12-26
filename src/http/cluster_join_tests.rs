use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use argon2::{Algorithm, Argon2, Params, Version, password_hash::PasswordHasher};
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sha2::Sha256;
use tempfile::TempDir;
use tokio::sync::{Mutex, watch};
use tower::util::ServiceExt as _;

use super::build_router;
use crate::{
    cloudflared_supervisor::{CloudflaredHealthHandle, CloudflaredStatus},
    cluster_metadata::ClusterMetadata,
    config::Config,
    ddns::{DdnsHealthHandle, DdnsStatus},
    domain::{Node, NodeQuotaReset},
    raft::{
        app::{BoxFuture, LocalRaft, RaftFacade},
        types::{ClientResponse, NodeMeta as RaftNodeMeta, raft_node_id_from_ulid},
    },
    reconcile::ReconcileHandle,
    state::{DesiredStateCommand, JsonSnapshotStore, StoreInit},
    xray_supervisor::XrayHealthHandle,
};

const TEST_ADMIN_TOKEN: &str = "testtoken";

#[derive(Clone)]
struct DeferredPromotionRaft {
    inner: LocalRaft,
    membership_changes: Arc<Mutex<Vec<&'static str>>>,
}

#[derive(Clone)]
struct BlockingCatchUpRaft {
    inner: LocalRaft,
    store: Arc<Mutex<JsonSnapshotStore>>,
    pending_xmux_endpoint: Arc<Mutex<Option<crate::domain::Endpoint>>>,
    wait_calls: Arc<Mutex<usize>>,
    promotion_calls: Arc<Mutex<usize>>,
}

impl RaftFacade for BlockingCatchUpRaft {
    fn metrics(&self) -> watch::Receiver<openraft::RaftMetrics<u64, RaftNodeMeta>> {
        <LocalRaft as RaftFacade>::metrics(&self.inner)
    }

    fn ensure_linearizable(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            <LocalRaft as RaftFacade>::ensure_linearizable(&self.inner).await?;
            if let Some(endpoint) = self.pending_xmux_endpoint.lock().await.take() {
                self.store
                    .lock()
                    .await
                    .state_mut()
                    .endpoints
                    .insert(endpoint.endpoint_id.clone(), endpoint);
            }
            Ok(())
        })
    }

    fn client_write(
        &self,
        cmd: DesiredStateCommand,
    ) -> BoxFuture<'_, anyhow::Result<ClientResponse>> {
        <LocalRaft as RaftFacade>::client_write(&self.inner, cmd)
    }

    fn add_learner(&self, node_id: u64, node: RaftNodeMeta) -> BoxFuture<'_, anyhow::Result<()>> {
        <LocalRaft as RaftFacade>::add_learner(&self.inner, node_id, node)
    }

    fn wait_learner_caught_up(
        &self,
        _node_id: u64,
        _required_log_index: u64,
        _timeout: std::time::Duration,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let wait_calls = self.wait_calls.clone();
        Box::pin(async move {
            *wait_calls.lock().await += 1;
            std::future::pending().await
        })
    }

    fn add_voters(
        &self,
        _node_ids: std::collections::BTreeSet<u64>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let promotion_calls = self.promotion_calls.clone();
        Box::pin(async move {
            *promotion_calls.lock().await += 1;
            Ok(())
        })
    }

    fn change_membership(
        &self,
        changes: openraft::ChangeMembers<u64, RaftNodeMeta>,
        retain: bool,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        <LocalRaft as RaftFacade>::change_membership(&self.inner, changes, retain)
    }
}

impl RaftFacade for DeferredPromotionRaft {
    fn metrics(&self) -> watch::Receiver<openraft::RaftMetrics<u64, RaftNodeMeta>> {
        <LocalRaft as RaftFacade>::metrics(&self.inner)
    }

    fn client_write(
        &self,
        cmd: DesiredStateCommand,
    ) -> BoxFuture<'_, anyhow::Result<ClientResponse>> {
        <LocalRaft as RaftFacade>::client_write(&self.inner, cmd)
    }

    fn add_learner(&self, node_id: u64, node: RaftNodeMeta) -> BoxFuture<'_, anyhow::Result<()>> {
        <LocalRaft as RaftFacade>::add_learner(&self.inner, node_id, node)
    }

    fn wait_learner_caught_up(
        &self,
        _node_id: u64,
        _required_log_index: u64,
        _timeout: Duration,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { std::future::pending::<anyhow::Result<()>>().await })
    }

    fn add_voters(
        &self,
        node_ids: std::collections::BTreeSet<u64>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let _ = node_ids;
            anyhow::bail!("simulated add_voters failure");
        })
    }

    fn change_membership(
        &self,
        changes: openraft::ChangeMembers<u64, RaftNodeMeta>,
        retain: bool,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let inner = self.inner.clone();
        let membership_changes = self.membership_changes.clone();
        let change_kind = match &changes {
            openraft::ChangeMembers::RemoveVoters(_) => "remove_voters",
            openraft::ChangeMembers::RemoveNodes(_) => "remove_nodes",
            _ => "other",
        };
        Box::pin(async move {
            membership_changes.lock().await.push(change_kind);
            <LocalRaft as RaftFacade>::change_membership(&inner, changes, retain).await
        })
    }
}

fn test_admin_token_hash() -> String {
    let params = Params::new(32, 1, 1, None).expect("argon2 params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt = argon2::password_hash::SaltString::encode_b64(b"xp-test-salt").expect("salt");
    argon2
        .hash_password(TEST_ADMIN_TOKEN.as_bytes(), &salt)
        .expect("hash_password")
        .to_string()
}

fn test_config(data_dir: PathBuf) -> Config {
    Config {
        bind: xp_test_fixtures::address_loopback_port0().parse().unwrap(),
        xray_api_addr: SocketAddr::from(([127, 0, 0, 1], 10085)),
        xray_health_interval_secs: 5,
        xray_health_fails_before_down: 4,
        xray_restart_mode: crate::config::XrayRestartMode::None,
        xray_restart_cooldown_secs: 30,
        xray_restart_timeout_secs: 20,
        xray_systemd_unit: "xray.service".to_string(),
        xray_openrc_service: "xray".to_string(),
        cloudflared_health_interval_secs: 5,
        cloudflared_health_fails_before_down: 3,
        cloudflared_monitor_mode: Some(crate::config::XrayRestartMode::None),
        cloudflared_restart_mode: crate::config::XrayRestartMode::None,
        cloudflared_restart_cooldown_secs: 30,
        cloudflared_restart_timeout_secs: 20,
        cloudflared_systemd_unit: "cloudflared.service".to_string(),
        cloudflared_openrc_service: "cloudflared".to_string(),
        data_dir,
        admin_token_hash: test_admin_token_hash(),
        metrics_scrape_token_hash: String::new(),
        prometheus_query_url: String::new(),
        prometheus_query_token: String::new(),
        prometheus_query_timeout_secs: 10,
        prometheus_query_max_window_days: 90,
        prometheus_query_cache_secs: 10,
        prometheus_query_max_concurrency: 4,
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        vless_canary_bind: SocketAddr::from((
            [127, 0, 0, 1],
            crate::config::DEFAULT_VLESS_CANARY_BIND_PORT,
        )),
        vless_canary_acme_directory_url: "https://acme-v02.api.letsencrypt.org/directory"
            .to_string(),
        vless_canary_acme_contact_email: String::new(),
        vless_canary_cloudflare_token_file: crate::config::DEFAULT_CLOUDFLARE_DDNS_TOKEN_FILE
            .to_string(),
        vless_canary_cloudflare_zone_id: String::new(),
        vless_canary_dns_propagation_timeout_secs: 180,
        default_vless_port: None,
        default_vless_server_names: None,
        default_vless_fingerprint: None,
        default_ss_port: None,
        reverse_mesh_enabled: true,
        cloudflare_ddns_enabled: false,
        cloudflare_ddns_token_file: crate::config::DEFAULT_CLOUDFLARE_DDNS_TOKEN_FILE.to_string(),
        cloudflare_ddns_zone_id: String::new(),
        cloudflare_ddns_ipv4_url: crate::public_ip_probe::DEFAULT_TRACE_URL.to_string(),
        cloudflare_ddns_ipv6_url: crate::public_ip_probe::DEFAULT_TRACE_URL.to_string(),
        cloudflare_ddns_interval_secs_with_monitor: 300,
        cloudflare_ddns_interval_secs_no_monitor: 60,
        cloudflare_ddns_fast_interval_secs: 30,
        cloudflare_ddns_fast_window_secs: 300,
        cloudflare_ddns_family_missing_grace: 3,
        endpoint_probe_skip_self_test: false,
        quota_poll_interval_secs: 10,
        quota_auto_unban: true,
        ip_geo_enabled: false,
        ip_geo_origin: "https://api.country.is".to_string(),
    }
}

fn req_authed_json(method: &str, uri: &str, value: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TEST_ADMIN_TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&value).unwrap()))
        .unwrap()
}

fn signed_join_token(cluster: &ClusterMetadata, ca_pem: &str, ca_key_pem: &str) -> String {
    #[derive(serde::Serialize)]
    struct SignedPayload<'a> {
        cluster_id: &'a str,
        leader_api_base_url: &'a str,
        cluster_ca_pem: &'a str,
        token_id: &'a str,
        expires_at: String,
    }

    let token_id = crate::id::new_ulid_string();
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(900))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let signed_payload = SignedPayload {
        cluster_id: &cluster.cluster_id,
        leader_api_base_url: &cluster.api_base_url,
        cluster_ca_pem: ca_pem,
        token_id: &token_id,
        expires_at: expires_at.clone(),
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(ca_key_pem.as_bytes()).unwrap();
    mac.update(&serde_json::to_vec(&signed_payload).unwrap());
    let secret =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "cluster_id": cluster.cluster_id,
            "leader_api_base_url": cluster.api_base_url,
            "cluster_ca_pem": ca_pem,
            "token_id": token_id,
            "one_time_secret": secret,
            "expires_at": expires_at,
        }))
        .unwrap(),
    )
}

#[allow(clippy::type_complexity)]
fn app_with_deferred_promotion(
    tmp: &TempDir,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    String,
    Arc<Mutex<Vec<&'static str>>>,
) {
    app_with_deferred_promotion_variant(tmp, false)
}

#[allow(clippy::type_complexity)]
fn app_with_deferred_promotion_with_stale_learner(
    tmp: &TempDir,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    String,
    Arc<Mutex<Vec<&'static str>>>,
) {
    app_with_deferred_promotion_variant(tmp, true)
}

#[allow(clippy::type_complexity)]
fn app_with_deferred_promotion_variant(
    tmp: &TempDir,
    with_stale_learner: bool,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    String,
    Arc<Mutex<Vec<&'static str>>>,
) {
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();
    let mut initial_store = JsonSnapshotStore::load_or_init(StoreInit {
        data_dir: config.data_dir.clone(),
        bootstrap_node_id: Some(cluster.node_id.clone()),
        bootstrap_node_name: config.node_name.clone(),
        bootstrap_access_host: config.access_host.clone(),
        bootstrap_api_base_url: config.api_base_url.clone(),
    })
    .unwrap();
    if with_stale_learner {
        let stale_node_id = xp_test_fixtures::identifier_ulid_b().to_owned();
        initial_store
            .upsert_node(crate::domain::Node {
                node_id: xp_test_fixtures::identifier_ulid_b().to_owned(),
                node_name: xp_test_fixtures::secondary_node_name().to_owned(),
                access_host: xp_test_fixtures::secondary_host().to_owned(),
                api_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: crate::domain::NodeQuotaReset::default(),
            })
            .unwrap();
        initial_store.state_mut().join_sessions.insert(
            stale_node_id.clone(),
            crate::join_session::JoinSession {
                node_id: xp_test_fixtures::identifier_ulid_b().to_owned(),
                request_fingerprint: "stale-fingerprint".to_owned(),
                signed_cert_pem: "stale-certificate".to_owned(),
                token_expires_at: (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
                activation_deadline: (chrono::Utc::now() - chrono::Duration::seconds(1))
                    .to_rfc3339(),
                required_log_index: 0,
                status: crate::join_session::JoinSessionStatus::Reserved,
                terminal_at: None,
            },
        );
    }
    let store = Arc::new(Mutex::new(initial_store));
    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let mut membership_nodes = std::collections::BTreeMap::from([(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    )]);
    if with_stale_learner {
        membership_nodes.insert(
            raft_node_id_from_ulid(xp_test_fixtures::identifier_ulid_b()).unwrap(),
            RaftNodeMeta {
                name: xp_test_fixtures::secondary_node_name().to_owned(),
                api_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
                raft_endpoint: xp_test_fixtures::secondary_api_url().to_owned(),
            },
        );
    }
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(
        None,
        openraft::Membership::new(
            vec![std::collections::BTreeSet::from([raft_id])],
            membership_nodes,
        ),
    ));
    let (_tx, rx) = watch::channel(metrics);
    let membership_changes = Arc::new(Mutex::new(Vec::new()));
    let raft: Arc<dyn RaftFacade> = Arc::new(DeferredPromotionRaft {
        inner: LocalRaft::new(store.clone(), rx),
        membership_changes: membership_changes.clone(),
    });
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let (node_runtime, _runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        DdnsHealthHandle::new_with_status(DdnsStatus::Disabled),
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let (geo_db_update, _geo_task) =
        crate::ip_geo_db::spawn_geo_db_update_worker(Arc::new(config.clone()), store.clone())
            .unwrap();
    let join_token = signed_join_token(&cluster, &ca_pem, &ca_key_pem);
    let router = build_router(
        config.clone(),
        store.clone(),
        ReconcileHandle::noop(),
        xray_health,
        cloudflared_health,
        node_runtime,
        crate::node_history::NodeHistoryHandle::from_config(&config),
        endpoint_probe,
        crate::node_egress_probe::NodeEgressProbeHandle::new_noop(
            cluster.node_id.clone(),
            store.clone(),
        ),
        cluster,
        ca_pem,
        Some(ca_key_pem),
        raft,
        None,
        geo_db_update,
    );
    (router, store, join_token, membership_changes)
}

#[allow(clippy::type_complexity)]
fn app_with_blocking_catch_up(
    tmp: &TempDir,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    Arc<Mutex<usize>>,
    Arc<Mutex<usize>>,
) {
    app_with_blocking_catch_up_and_pending_xmux(tmp, None)
}

#[allow(clippy::type_complexity)]
fn app_with_blocking_catch_up_and_pending_xmux(
    tmp: &TempDir,
    pending_xmux_endpoint: Option<crate::domain::Endpoint>,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    Arc<Mutex<usize>>,
    Arc<Mutex<usize>>,
) {
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();
    let store = Arc::new(Mutex::new(
        JsonSnapshotStore::load_or_init(StoreInit {
            data_dir: config.data_dir.clone(),
            bootstrap_node_id: Some(cluster.node_id.clone()),
            bootstrap_node_name: config.node_name.clone(),
            bootstrap_access_host: config.access_host.clone(),
            bootstrap_api_base_url: config.api_base_url.clone(),
        })
        .unwrap(),
    ));
    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(
        None,
        openraft::Membership::new(
            vec![std::collections::BTreeSet::from([raft_id])],
            std::collections::BTreeMap::from([(
                raft_id,
                RaftNodeMeta {
                    name: cluster.node_name.clone(),
                    api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
                    raft_endpoint: xp_test_fixtures::primary_api_url().to_owned(),
                },
            )]),
        ),
    ));
    let (_tx, rx) = watch::channel(metrics);
    let wait_calls = Arc::new(Mutex::new(0));
    let promotion_calls = Arc::new(Mutex::new(0));
    let raft: Arc<dyn RaftFacade> = Arc::new(BlockingCatchUpRaft {
        inner: LocalRaft::new(store.clone(), rx),
        store: store.clone(),
        pending_xmux_endpoint: Arc::new(Mutex::new(pending_xmux_endpoint)),
        wait_calls: wait_calls.clone(),
        promotion_calls: promotion_calls.clone(),
    });
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let (node_runtime, _runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        DdnsHealthHandle::new_with_status(DdnsStatus::Disabled),
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let (geo_db_update, _geo_task) =
        crate::ip_geo_db::spawn_geo_db_update_worker(Arc::new(config.clone()), store.clone())
            .unwrap();
    let router = build_router(
        config.clone(),
        store.clone(),
        ReconcileHandle::noop(),
        xray_health,
        cloudflared_health,
        node_runtime,
        crate::node_history::NodeHistoryHandle::from_config(&config),
        endpoint_probe,
        crate::node_egress_probe::NodeEgressProbeHandle::new_noop(
            cluster.node_id.clone(),
            store.clone(),
        ),
        cluster,
        ca_pem,
        Some(ca_key_pem),
        raft,
        None,
        geo_db_update,
    );
    (router, store, wait_calls, promotion_calls)
}

#[tokio::test]
async fn cluster_join_requires_xmux_capability_when_custom_settings_exist() {
    let tmp = TempDir::new().unwrap();
    let (app, _store, _, _) = app_with_blocking_catch_up_and_pending_xmux(
        &tmp,
        Some(crate::domain::Endpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().to_owned(),
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            tag: xp_test_fixtures::primary_endpoint_tag().to_owned(),
            kind: crate::domain::EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: json!({"mihomo_xmux": {"max_connections": "2"}}),
        }),
    );
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();
    let join_token = signed_join_token(&cluster, &ca_pem, &ca_key_pem);
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();
    let mut request = json!({
        "join_token": join_token,
        "node_name": "node-2",
        "access_host": "example.com",
        "api_base_url": "https://node-2.internal:8443",
        "csr_pem": csr.csr_pem,
    });
    let response = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            request.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    request["xmux_settings_v1"] = json!(true);
    let response = app
        .oneshot(req_authed_json("POST", "/api/cluster/join", request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn cluster_join_returns_bootstrap_before_learner_catch_up() {
    let tmp = TempDir::new().unwrap();
    let (app, _store, wait_calls, promotion_calls) = app_with_blocking_catch_up(&tmp);
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();
    let join_token = signed_join_token(&cluster, &ca_pem, &ca_key_pem);
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();

    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.clone().oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            json!({
                "join_token": join_token.clone(),
                "node_name": "node-2",
                "access_host": "example.com",
                "api_base_url": "https://node-2.internal:8443",
                "csr_pem": csr.csr_pem.clone(),
            }),
        )),
    )
    .await
    .expect("bootstrap response must not wait for learner catch-up")
    .unwrap();

    let response_status = response.status();
    let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        response_status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&response_body)
    );
    let response_json: Value = serde_json::from_slice(&response_body).unwrap();
    assert_eq!(
        response_json["xp_admin_token_hash"],
        test_admin_token_hash(),
        "join bootstrap must carry the cluster admin-token hash"
    );

    let retry = app
        .oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            json!({
                "join_token": join_token,
                "node_name": "node-2",
                "access_host": "example.com",
                "api_base_url": "https://node-2.internal:8443",
                "csr_pem": csr.csr_pem,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(*wait_calls.lock().await, 0);
    assert_eq!(*promotion_calls.lock().await, 0);
}

#[tokio::test]
async fn cluster_join_rejects_pending_replay_after_activation_deadline() {
    let tmp = TempDir::new().unwrap();
    let (app, store, _wait_calls, _promotion_calls) = app_with_blocking_catch_up(&tmp);
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();
    let join_token = signed_join_token(&cluster, &ca_pem, &ca_key_pem);
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();
    let request = json!({
        "join_token": join_token,
        "node_name": "node-2",
        "access_host": "example.com",
        "api_base_url": "https://node-2.internal:8443",
        "csr_pem": csr.csr_pem,
    });

    let initial = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            request.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(initial.status(), StatusCode::OK);
    {
        let mut store = store.lock().await;
        store
            .state_mut()
            .join_sessions
            .get_mut(&decoded.token_id)
            .unwrap()
            .activation_deadline = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
        store.save().unwrap();
    }

    let retry = app
        .oneshot(req_authed_json("POST", "/api/cluster/join", request))
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cluster_join_keeps_the_reservation_prepared_until_metrics_observe_the_learner() {
    let tmp = TempDir::new().unwrap();
    let (app, store, join_token, membership_changes) = app_with_deferred_promotion(&tmp);
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();

    let res = tokio::time::timeout(
        Duration::from_secs(1),
        app.oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            json!({
                "join_token": join_token,
                "node_name": "node-2",
                "access_host": "example.com",
                "api_base_url": "https://node-2.internal:8443",
                "csr_pem": csr.csr_pem,
            }),
        )),
    )
    .await
    .expect("join response must not wait for learner promotion")
    .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    let store = store.lock().await;
    assert!(store.get_node(&decoded.token_id).is_some());
    assert_eq!(
        store
            .state()
            .join_sessions
            .get(&decoded.token_id)
            .unwrap()
            .status,
        crate::join_session::JoinSessionStatus::Reserved
    );
    assert_eq!(
        store.state().active_membership_operation().unwrap().phase,
        crate::state::MembershipOperationPhase::Prepared
    );
    assert!(membership_changes.lock().await.is_empty());
}

#[tokio::test]
async fn cluster_join_allows_fresh_join_with_unrelated_stale_learner() {
    let tmp = TempDir::new().unwrap();
    let (app, store, join_token, membership_changes) =
        app_with_deferred_promotion_with_stale_learner(&tmp);
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();

    let response = app
        .oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            json!({
                "join_token": join_token,
                "node_name": "node-2",
                "access_host": "example.com",
                "api_base_url": "https://node-2.internal:8443",
                "csr_pem": csr.csr_pem,
            }),
        ))
        .await
        .unwrap();

    let response_status = response.status();
    let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        response_status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&response_body)
    );

    let store = store.lock().await;
    assert!(store.get_node(&decoded.token_id).is_some());
    assert!(
        store
            .get_node(xp_test_fixtures::identifier_ulid_b())
            .is_some()
    );
    assert_eq!(
        store
            .state()
            .join_sessions
            .get(xp_test_fixtures::identifier_ulid_b())
            .unwrap()
            .status,
        crate::join_session::JoinSessionStatus::Expired
    );
    assert!(
        store
            .state()
            .join_sessions
            .get(xp_test_fixtures::identifier_ulid_b())
            .unwrap()
            .terminal_at
            .is_some()
    );
    assert_eq!(
        store.state().active_membership_operation().unwrap().kind,
        crate::state::MembershipOperationKind::Join
    );
    assert!(membership_changes.lock().await.is_empty());
}

/// After a rejoin records its durable `Restore`, the node still calls `xp join` to obtain
/// bootstrap material. That call must replay bootstrap instead of minting a competing Join: the
/// store allows only one active lifecycle operation, so a second one would be rejected and the
/// node would never receive its certificate.
#[tokio::test]
async fn cluster_join_after_rejoin_replays_bootstrap_without_a_second_operation() {
    let tmp = TempDir::new().unwrap();
    let (app, store, _wait_calls, _promotion_calls) = app_with_blocking_catch_up(&tmp);
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();

    // The rejoin recorded a Restore for an absent DesiredState node.
    let rejoined = Node {
        node_id: xp_test_fixtures::identifier_ulid_e().to_owned(),
        node_name: xp_test_fixtures::label_hinet().to_owned(),
        access_host: xp_test_fixtures::host_fixture494().to_owned(),
        api_base_url: xp_test_fixtures::service_fixture495().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    store.lock().await.upsert_node(rejoined.clone()).unwrap();
    let rejoined_raft_id = raft_node_id_from_ulid(&rejoined.node_id).unwrap();
    store
        .lock()
        .await
        .apply_command_and_save(
            crate::state::DesiredStateCommand::BeginMembershipOperation {
                operation: Box::new(crate::state::MembershipOperation {
                    operation_id: crate::id::new_ulid_string(),
                    kind: crate::state::MembershipOperationKind::Restore,
                    raft_node_id: rejoined_raft_id,
                    node_id: Some(xp_test_fixtures::identifier_ulid_e().to_owned()),
                    expected_membership: "rejoin".to_string(),
                    phase: crate::state::MembershipOperationPhase::Prepared,
                    legacy: false,
                    remove_learner: false,
                    delete_endpoints: false,
                    expected_endpoint_ids: Vec::new(),
                    expected_endpoint_tags: Vec::new(),
                    created_at: xp_test_fixtures::baseline_timestamp().to_owned(),
                    next_retry_at: None,
                    terminal_at: None,
                    evidence: Some("operator-approved rejoin".to_string()),
                }),
                node: None,
                join_session: None,
            },
        )
        .expect("seed the rejoin Restore");

    // Its join token is bound to that same identity.
    let join_token = token_bound_to(&cluster, &ca_pem, &ca_key_pem, &rejoined.node_id);
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();
    let response = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/cluster/join",
            json!({
                "join_token": join_token,
                "node_name": rejoined.node_name,
                "access_host": rejoined.access_host,
                "api_base_url": rejoined.api_base_url,
                "csr_pem": csr.csr_pem,
                "xmux_settings_v1": true,
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice::<serde_json::Value>(&body).unwrap();
    assert_eq!(body["node_id"], rejoined.node_id.as_str());
    assert!(
        body["signed_cert_pem"]
            .as_str()
            .is_some_and(|pem| !pem.is_empty()),
        "the rejoin target must receive its signed certificate"
    );
    // Still exactly the Restore: no competing Join was created.
    let active = store
        .lock()
        .await
        .state()
        .active_membership_operation()
        .cloned()
        .expect("the Restore remains active");
    assert_eq!(
        active.kind,
        crate::state::MembershipOperationKind::Restore,
        "join must not displace the rejoin's Restore"
    );
}

fn token_bound_to(
    cluster: &ClusterMetadata,
    ca_pem: &str,
    ca_key_pem: &str,
    node_id: &str,
) -> String {
    crate::cluster_identity::JoinToken::issue_signed_for_identity(
        cluster.cluster_id.clone(),
        cluster.api_base_url.clone(),
        ca_pem,
        node_id,
        900,
        chrono::Utc::now(),
        ca_key_pem,
    )
    .encode_base64url_json()
}
