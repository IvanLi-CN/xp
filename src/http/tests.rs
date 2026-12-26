use std::{ffi::OsString, net::SocketAddr, path::PathBuf, sync::Arc};

use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, Uri, header},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use pretty_assertions::assert_eq;
use serde_json::{Value, json};
use serde_yaml::Value as YamlValue;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::sync::{Mutex, mpsc, watch};
use tower::util::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
#[path = "tests/admin_auth_tests.rs"]
mod admin_auth_tests;
#[path = "tests/browser_cors.rs"]
mod browser_cors_routes;
#[path = "tests/follower_draft.rs"]
mod follower_draft;
#[path = "tests/history_recovery_preflight.rs"]
mod history_recovery_preflight;
#[path = "tests/history_repository.rs"]
mod history_repository;
#[path = "tests/ingress_runtime.rs"]
mod ingress_runtime;
mod managed_vless_create;
#[path = "tests/metrics_publication.rs"]
mod metrics_publication;
#[path = "tests/mihomo_external_resource.rs"]
mod mihomo_external_resource;
mod mihomo_import_tests;
#[path = "tests/mihomo_resource_route.rs"]
mod mihomo_resource_route;
mod mihomo_smux;
#[path = "tests/node_versions.rs"]
mod node_versions;
#[path = "tests/platform_assets.rs"]
mod platform_assets;
#[path = "tests/prometheus_history.rs"]
mod prometheus_history;
#[path = "tests/prometheus_history_probe.rs"]
mod prometheus_history_probe;
#[path = "tests/prometheus_history_tcp.rs"]
mod prometheus_history_tcp;
#[path = "tests/prometheus_history_traffic.rs"]
mod prometheus_history_traffic;
mod resource_error;
#[path = "tests/stale_learner_retirement.rs"]
mod stale_learner_retirement;
#[path = "tests/status_events.rs"]
mod status_events;
mod tcp_connections_compact;
#[path = "tests/unreachable_voter_eviction.rs"]
mod unreachable_voter_eviction;
mod vless_xhttp;
use crate::{
    cloudflared_supervisor::{CloudflaredHealthHandle, CloudflaredStatus},
    cluster_metadata::ClusterMetadata,
    config::Config,
    ddns::{DdnsHealthHandle, DdnsStatus},
    domain::{EndpointKind, Node, NodeQuotaReset, QuotaResetSource},
    history_sync::{CanonicalSegment, Cursor, RelayFrame, RelayKeypair, SyncRecord},
    http::build_router,
    id::{is_ulid_string, new_ulid_string},
    inbound_ip_usage::PersistedInboundIpGeo,
    protocol::{
        RealityConfig, RealityKeys, Ss2022EndpointMeta, VlessRealityVisionTcpEndpointMeta,
        ss2022_password,
    },
    raft::{
        app::LocalRaft,
        types::{NodeMeta as RaftNodeMeta, raft_node_id_from_ulid},
    },
    reconcile::{ReconcileHandle, ReconcileRequest},
    state::{
        DesiredStateCommand, EndpointProbeNodeSample, JsonSnapshotStore, NodeEgressProbeState,
        NodeSubscriptionRegion, StoreInit,
        history_repository::{
            control::{RepositoryCapacity, RepositoryMember, RepositoryMembership},
            identity::{
                Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey,
            },
            replica::rendezvous_collectors,
        },
        membership_key,
    },
    xray_supervisor::XrayHealthHandle,
};
#[derive(Clone)]
struct PanickingRaft {
    inner: LocalRaft,
    panic_on_add_learner: bool,
    panic_on_change_membership: bool,
    hang_on_change_membership: bool,
}

impl crate::raft::app::RaftFacade for PanickingRaft {
    fn metrics(&self) -> watch::Receiver<openraft::RaftMetrics<u64, crate::raft::types::NodeMeta>> {
        <LocalRaft as crate::raft::app::RaftFacade>::metrics(&self.inner)
    }

    fn client_write(
        &self,
        cmd: DesiredStateCommand,
    ) -> crate::raft::app::BoxFuture<'_, anyhow::Result<crate::raft::types::ClientResponse>> {
        <LocalRaft as crate::raft::app::RaftFacade>::client_write(&self.inner, cmd)
    }

    fn add_learner(
        &self,
        node_id: u64,
        node: crate::raft::types::NodeMeta,
    ) -> crate::raft::app::BoxFuture<'_, anyhow::Result<()>> {
        if self.panic_on_add_learner {
            return Box::pin(async move {
                let _ = (node_id, node);
                panic!("simulated add_learner panic");
            });
        }
        <LocalRaft as crate::raft::app::RaftFacade>::add_learner(&self.inner, node_id, node)
    }

    fn add_voters(
        &self,
        node_ids: std::collections::BTreeSet<u64>,
    ) -> crate::raft::app::BoxFuture<'_, anyhow::Result<()>> {
        <LocalRaft as crate::raft::app::RaftFacade>::add_voters(&self.inner, node_ids)
    }

    fn change_membership(
        &self,
        changes: openraft::ChangeMembers<u64, crate::raft::types::NodeMeta>,
        retain: bool,
    ) -> crate::raft::app::BoxFuture<'_, anyhow::Result<()>> {
        if self.hang_on_change_membership {
            return Box::pin(async move {
                let _ = (changes, retain);
                std::future::pending::<anyhow::Result<()>>().await
            });
        }
        if self.panic_on_change_membership {
            return Box::pin(async move {
                let _ = (changes, retain);
                panic!("simulated change_membership panic");
            });
        }
        <LocalRaft as crate::raft::app::RaftFacade>::change_membership(&self.inner, changes, retain)
    }
}

pub(super) fn test_config(data_dir: PathBuf) -> Config {
    let hash = test_admin_token_hash();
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
        admin_token_hash: hash,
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

const TEST_ADMIN_TOKEN: &str = "testtoken";

#[derive(Debug, Default)]
struct TestGeoLookup;

impl crate::inbound_ip_usage::GeoLookup for TestGeoLookup {
    fn lookup(&self, _ip: &str) -> crate::inbound_ip_usage::PersistedInboundIpGeo {
        crate::inbound_ip_usage::PersistedInboundIpGeo::default()
    }
}

fn test_admin_token_hash() -> String {
    // Keep tests fast: use a deterministic, low-cost argon2id hash.
    let params = Params::new(32, 1, 1, None).expect("argon2 params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt = SaltString::encode_b64(b"xp-test-salt").expect("salt");
    argon2
        .hash_password(TEST_ADMIN_TOKEN.as_bytes(), &salt)
        .expect("hash_password")
        .to_string()
}

pub(super) fn test_store_init(config: &Config, bootstrap_node_id: Option<String>) -> StoreInit {
    StoreInit {
        data_dir: config.data_dir.clone(),
        bootstrap_node_id,
        bootstrap_node_name: config.node_name.clone(),
        bootstrap_access_host: config.access_host.clone(),
        bootstrap_api_base_url: config.api_base_url.clone(),
    }
}

pub(super) fn test_geo_db_update_handle(
    config: &Config,
    store: Arc<Mutex<JsonSnapshotStore>>,
) -> crate::ip_geo_db::GeoDbUpdateHandle {
    let (handle, _task) =
        crate::ip_geo_db::spawn_geo_db_update_worker(Arc::new(config.clone()), store).unwrap();
    handle
}

pub(super) fn app_with(
    tmp: &TempDir,
    reconcile: ReconcileHandle,
) -> (axum::Router, Arc<Mutex<JsonSnapshotStore>>) {
    let (router, store, _monitor) =
        app_with_config(tmp, reconcile, test_config(tmp.path().to_path_buf()));
    (router, store)
}

/// The router plus the resource monitor it serves scrapes from, so a route test can publish a
/// known sample instead of whatever the host happened to read.
fn app_with_config(
    tmp: &TempDir,
    reconcile: ReconcileHandle,
    config: Config,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    crate::resource_monitoring::ResourceMonitorHandle,
) {
    let mut cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    cluster.node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
    cluster.save(tmp.path()).unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();

    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    let (mesh_telemetry, mesh_client) =
        super::mesh_handles(&config, &cluster, &reconcile, &cluster_ca_pem);
    let (router, resource_monitor) = super::build_router_with_mesh_telemetry(
        config.clone(),
        store.clone(),
        reconcile,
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
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
        mesh_telemetry,
        mesh_client,
    );
    (router, store, resource_monitor)
}

fn build_app_with_cluster_store_and_raft(
    config: Config,
    cluster: ClusterMetadata,
    store: Arc<Mutex<JsonSnapshotStore>>,
    raft: Arc<dyn crate::raft::app::RaftFacade>,
    reconcile: ReconcileHandle,
) -> axum::Router {
    let cluster_ca_pem = cluster.read_cluster_ca_pem(&config.data_dir).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(&config.data_dir).unwrap();
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    build_router(
        config.clone(),
        store.clone(),
        reconcile,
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
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
    )
}

fn valid_ingress_runtime(value: &serde_json::Map<String, Value>) -> bool {
    matches!(
        value.get("runtime").and_then(Value::as_str),
        Some("xray" | "xp-proxy")
    ) && matches!(
        value.get("status").and_then(Value::as_str),
        Some("disabled" | "up" | "degraded" | "down" | "unknown")
    )
}

#[tokio::test]
async fn version_check_uses_github_and_caches_and_compares() {
    struct EnvGuard {
        repo: Option<OsString>,
        api_base: Option<OsString>,
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match self.repo.take() {
                    Some(v) => std::env::set_var("XP_OPS_GITHUB_REPO", v),
                    None => std::env::remove_var("XP_OPS_GITHUB_REPO"),
                }
                match self.api_base.take() {
                    Some(v) => std::env::set_var("XP_OPS_GITHUB_API_BASE_URL", v),
                    None => std::env::remove_var("XP_OPS_GITHUB_API_BASE_URL"),
                }
            }
        }
    }

    let _guard = EnvGuard {
        repo: std::env::var_os("XP_OPS_GITHUB_REPO"),
        api_base: std::env::var_os("XP_OPS_GITHUB_API_BASE_URL"),
    };

    // semver compare + caching (second call must not hit upstream)
    {
        fn parse_simple_semver(raw: &str) -> Option<(u64, u64, u64)> {
            let raw = raw.trim();
            let raw = raw
                .strip_prefix('v')
                .or_else(|| raw.strip_prefix('V'))
                .unwrap_or(raw);
            let core = raw.split(['-', '+']).next()?;
            let mut parts = core.split('.');
            let major: u64 = parts.next()?.parse().ok()?;
            let minor: u64 = parts.next()?.parse().ok()?;
            let patch: u64 = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some((major, minor, patch))
        }

        // This test runs in CI and also in the release workflow where XP_BUILD_VERSION can set
        // crate::version::VERSION to a prerelease like `0.2.0-rc.1`. Use a mocked tag that is
        // always strictly higher than the current core semver to keep the expectation stable.
        let latest_tag = parse_simple_semver(crate::version::VERSION)
            .map(|(major, minor, patch)| format!("v{major}.{minor}.{}", patch + 1))
            .unwrap_or_else(|| "v99.99.99".to_string());

        let github = MockServer::start().await;
        unsafe {
            std::env::set_var("XP_OPS_GITHUB_API_BASE_URL", github.uri());
            std::env::set_var("XP_OPS_GITHUB_REPO", "acme/xp");
        }

        Mock::given(method("GET"))
            .and(path("/repos/acme/xp/releases/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tag_name": latest_tag,
                "published_at": xp_test_fixtures::release_http_timestamp()
            })))
            .mount(&github)
            .await;

        let tmp = TempDir::new().unwrap();
        let app = app(&tmp);
        let get = |uri| app.clone().oneshot(req("GET", uri));

        let res = get("/api/version/check").await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let body = body_json(res).await;
        assert_eq!(
            body.pointer("/current/package").and_then(|v| v.as_str()),
            Some(crate::version::VERSION)
        );
        assert_eq!(
            body.pointer("/latest/release_tag").and_then(|v| v.as_str()),
            Some(latest_tag.as_str())
        );
        assert_eq!(body.get("has_update").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            body.get("compare_reason").and_then(|v| v.as_str()),
            Some("semver")
        );
        assert_eq!(
            body.pointer("/source/repo").and_then(|v| v.as_str()),
            Some("acme/xp")
        );
        assert_eq!(
            body.pointer("/source/api_base").and_then(|v| v.as_str()),
            Some(github.uri().as_str())
        );

        let res = get("/api/version/check").await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let requests = github.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/repos/acme/xp/releases/latest");

        let res = app
            .clone()
            .oneshot(req_authed("GET", "/api/version/check?refresh=1"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let requests = github.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].url.path(), "/repos/acme/xp/releases/latest");
    }

    // uncomparable compare semantics
    {
        let github = MockServer::start().await;
        unsafe {
            std::env::set_var("XP_OPS_GITHUB_API_BASE_URL", github.uri());
            std::env::set_var("XP_OPS_GITHUB_REPO", "acme/xp2");
        }

        Mock::given(method("GET"))
            .and(path("/repos/acme/xp2/releases/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tag_name": "main",
                "published_at": xp_test_fixtures::release_http_timestamp()
            })))
            .mount(&github)
            .await;

        let tmp = TempDir::new().unwrap();
        let app = app(&tmp);

        let req = Request::builder()
            .method("GET")
            .uri("/api/version/check")
            .header(header::ACCEPT, "application/json")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let body = body_json(res).await;
        assert!(body.get("has_update").is_some());
        assert!(body.get("has_update").unwrap().is_null());
        assert_eq!(
            body.get("compare_reason").and_then(|v| v.as_str()),
            Some("uncomparable")
        );
    }

    // upstream parse failure => 502
    {
        let github = MockServer::start().await;
        unsafe {
            std::env::set_var("XP_OPS_GITHUB_API_BASE_URL", github.uri());
            std::env::set_var("XP_OPS_GITHUB_REPO", "acme/xp3");
        }

        Mock::given(method("GET"))
            .and(path("/repos/acme/xp3/releases/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "published_at": xp_test_fixtures::release_http_timestamp()
            })))
            .mount(&github)
            .await;

        let tmp = TempDir::new().unwrap();
        let app = app(&tmp);

        let req = Request::builder()
            .method("GET")
            .uri("/api/version/check")
            .header(header::ACCEPT, "application/json")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    }
}

pub(super) fn leader_raft(
    store: Arc<Mutex<JsonSnapshotStore>>,
    cluster: &ClusterMetadata,
) -> Arc<dyn crate::raft::app::RaftFacade> {
    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    let membership =
        openraft::Membership::new(vec![std::collections::BTreeSet::from([raft_id])], nodes);
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = watch::channel(metrics);
    Arc::new(LocalRaft::new(store, rx))
}

fn no_leader_raft(
    store: Arc<Mutex<JsonSnapshotStore>>,
    cluster: &ClusterMetadata,
) -> Arc<dyn crate::raft::app::RaftFacade> {
    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Follower;
    metrics.current_leader = None;
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    let membership =
        openraft::Membership::new(vec![std::collections::BTreeSet::from([raft_id])], nodes);
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = watch::channel(metrics);
    Arc::new(LocalRaft::new(store, rx))
}

pub(super) fn app(tmp: &TempDir) -> axum::Router {
    app_with(tmp, ReconcileHandle::noop()).0
}

fn drain_reconcile_requests(
    rx: &mut mpsc::UnboundedReceiver<ReconcileRequest>,
) -> Vec<ReconcileRequest> {
    let mut out = Vec::new();
    while let Ok(req) = rx.try_recv() {
        out.push(req);
    }
    out
}

fn req(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

fn issue_signed_join_token_for_tests(
    cluster_id: &str,
    leader_api_base_url: &str,
    cluster_ca_pem: &str,
    cluster_ca_key_pem: &str,
    token_id: &str,
) -> String {
    #[derive(serde::Serialize)]
    struct SignedPayload<'a> {
        cluster_id: &'a str,
        leader_api_base_url: &'a str,
        cluster_ca_pem: &'a str,
        token_id: &'a str,
        expires_at: String,
    }

    let expires_at = chrono::Utc::now() + chrono::Duration::seconds(900);
    let expires_at_rfc3339 = expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let signed_payload = SignedPayload {
        cluster_id,
        leader_api_base_url,
        cluster_ca_pem,
        token_id,
        expires_at: expires_at_rfc3339.clone(),
    };

    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(cluster_ca_key_pem.as_bytes()).unwrap();
    mac.update(&serde_json::to_vec(&signed_payload).unwrap());
    let secret =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());

    let token = json!({
        "cluster_id": cluster_id,
        "leader_api_base_url": leader_api_base_url,
        "cluster_ca_pem": cluster_ca_pem,
        "token_id": token_id,
        "one_time_secret": secret,
        "expires_at": expires_at_rfc3339,
    });

    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&token).unwrap())
}

pub(super) fn req_authed(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer testtoken")
        .body(Body::empty())
        .unwrap()
}

fn req_json(method: &str, uri: &str, value: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&value).unwrap()))
        .unwrap()
}

pub(super) fn req_authed_json(method: &str, uri: &str, value: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer testtoken")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&value).unwrap()))
        .unwrap()
}

fn sample_node_egress_probe(region: NodeSubscriptionRegion) -> NodeEgressProbeState {
    let (country, region_name, city, operator, _ip) = match region {
        NodeSubscriptionRegion::Japan => ("JP", "Tokyo", "Tokyo", "Example JP", "203.0.113.10"),
        NodeSubscriptionRegion::HongKong => {
            ("HK", "Hong Kong", "Hong Kong", "Example HK", "203.0.113.20")
        }
        NodeSubscriptionRegion::Taiwan => ("TW", "Taiwan", "Taipei", "ExampleNet", "203.0.113.30"),
        NodeSubscriptionRegion::Korea => ("KR", "Seoul", "Seoul", "Example KR", "203.0.113.40"),
        NodeSubscriptionRegion::Singapore => {
            ("SG", "Singapore", "Singapore", "Example SG", "203.0.113.50")
        }
        NodeSubscriptionRegion::Us => {
            ("US", "California", "San Jose", "Example US", "203.0.113.60")
        }
        NodeSubscriptionRegion::Other => {
            ("DE", "Bavaria", "Munich", "Example Other", "203.0.113.70")
        }
    };

    NodeEgressProbeState {
        public_ipv4: Some(xp_test_fixtures::address_documentation203_0_113_30().to_owned()),
        public_ipv6: None,
        selected_public_ip: Some(xp_test_fixtures::address_documentation203_0_113_30().to_owned()),
        geo: PersistedInboundIpGeo {
            country: country.to_string(),
            region: region_name.to_string(),
            city: city.to_string(),
            operator: operator.to_string(),
        },
        subscription_region: region,
        checked_at: xp_test_fixtures::timestamp_at20240101_t092500_z().to_owned(),
        last_success_ipv4_at: Some(xp_test_fixtures::timestamp_at20990101_t000000_z().to_owned()),
        last_success_ipv6_at: None,
        last_success_at: Some(xp_test_fixtures::timestamp_at20990101_t000000_z().to_owned()),
        classification_invalidated_at: None,
        error_summary: None,
    }
}
async fn record_inbound_ip_usage_samples(
    store: &Arc<Mutex<JsonSnapshotStore>>,
    minute: chrono::DateTime<chrono::Utc>,
    online_stats_unavailable: bool,
    samples: Vec<crate::inbound_ip_usage::InboundIpMinuteSample>,
) {
    let mut store = store.lock().await;
    let geo_resolver = TestGeoLookup;
    store
        .record_inbound_ip_usage_samples(
            minute,
            online_stats_unavailable,
            &samples,
            &geo_resolver,
            true,
        )
        .unwrap();
}

fn add_cluster_node(store: &mut JsonSnapshotStore, node_id: &str, node_name: fn() -> &'static str) {
    DesiredStateCommand::UpsertNode {
        node: Node {
            node_id: node_id.to_owned(),
            node_name: node_name().to_owned(),
            access_host: xp_test_fixtures::host_fixture566().to_owned(),
            api_base_url: xp_test_fixtures::service_fixture567().to_owned(),
            quota_limit_bytes: 0,
            quota_reset: NodeQuotaReset::default(),
        },
        join_session: None,
    }
    .apply(store.state_mut())
    .unwrap();
}
fn probe_hour_now() -> String {
    crate::endpoint_probe::format_hour_key(chrono::Utc::now())
}

fn endpoint_probe_sample(
    ok: bool,
    skipped: bool,
    latency_ms: Option<u32>,
) -> EndpointProbeNodeSample {
    EndpointProbeNodeSample {
        ok,
        skipped,
        checked_at: xp_test_fixtures::timestamp_at20240101_t092800_z().to_owned(),
        latency_ms,
        target_id: None,
        target_url: None,
        error: if ok || skipped {
            None
        } else {
            Some("probe failed".to_string())
        },
        config_hash: xp_test_fixtures::primary_probe_config_hash().to_owned(),
    }
}

fn extract_asset_paths_from_index_html(html: &str) -> Vec<String> {
    let mut out = Vec::new();

    for needle in ["src=\"/assets/", "href=\"/assets/"] {
        let mut rest = html;
        while let Some(start) = rest.find(needle) {
            let after = &rest[start + needle.len()..];
            let Some(end) = after.find('"') else {
                break;
            };
            out.push(format!("/assets/{}", &after[..end]));
            rest = &after[end..];
        }
    }

    out.sort();
    out.dedup();
    out
}

async fn body_bytes(res: axum::response::Response) -> Bytes {
    res.into_body().collect().await.unwrap().to_bytes()
}

pub(super) async fn body_json(res: axum::response::Response) -> Value {
    let bytes = body_bytes(res).await;
    serde_json::from_slice(&bytes).unwrap()
}

async fn body_text(res: axum::response::Response) -> String {
    let bytes = body_bytes(res).await;
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn read_sse_until(body: &mut Body, marker: &str) -> String {
    let mut out = String::new();
    for _ in 0..6 {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .expect("timed out waiting for SSE frame")
            .expect("SSE stream ended before expected event")
            .expect("failed to read SSE frame");
        if let Ok(data) = frame.into_data() {
            out.push_str(std::str::from_utf8(&data).unwrap());
            if out.contains(marker) {
                break;
            }
        }
    }
    out
}

fn warning_codes(value: &Value) -> Vec<String> {
    let mut out = value
        .as_array()
        .expect("warnings array")
        .iter()
        .filter_map(|item| item.get("code").and_then(Value::as_str))
        .map(str::to_string)
        .collect::<Vec<_>>();
    out.sort();
    out
}

fn series_count_at(series: &Value, minute: &str) -> u64 {
    series
        .as_array()
        .expect("series array")
        .iter()
        .find(|item| item.get("minute").and_then(Value::as_str) == Some(minute))
        .and_then(|item| item.get("count").and_then(Value::as_u64))
        .unwrap_or_default()
}

pub(super) async fn set_bootstrap_node_access_host(
    store: &Arc<Mutex<JsonSnapshotStore>>,
    access_host: &str,
) {
    let mut store = store.lock().await;
    let node_id = store
        .state()
        .nodes
        .keys()
        .next()
        .cloned()
        .expect("expected a bootstrap node");
    store
        .state_mut()
        .nodes
        .get_mut(&node_id)
        .unwrap()
        .access_host = access_host.to_string();
    store
        .state_mut()
        .node_egress_probes
        .entry(node_id)
        .or_insert_with(|| sample_node_egress_probe(NodeSubscriptionRegion::Japan));
    store.save().unwrap();
}

#[tokio::test]
#[ignore = "requires generated web/dist assets"]
async fn ui_serves_index_at_root_and_embedded_assets() {
    let tmp = TempDir::new().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    {
        let mut store = store.lock().await;
        let state = store.state_mut();
        state
            .nodes
            .values_mut()
            .next()
            .expect("expected a bootstrap node")
            .api_base_url = xp_test_fixtures::primary_api_url().to_string();
        state.nodes.insert(
            xp_test_fixtures::secondary_node_id().to_string(),
            Node {
                node_id: xp_test_fixtures::secondary_node_id().to_string(),
                node_name: xp_test_fixtures::secondary_node_name().to_string(),
                access_host: xp_test_fixtures::secondary_host().to_string(),
                api_base_url: xp_test_fixtures::secondary_api_url().to_string(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        state.nodes.insert(
            xp_test_fixtures::node_id_fixture560().to_string(),
            Node {
                node_id: xp_test_fixtures::node_id_fixture560().to_string(),
                node_name: xp_test_fixtures::node_name_fixture86().to_string(),
                access_host: xp_test_fixtures::host_fixture88().to_string(),
                api_base_url: xp_test_fixtures::url_tcp_origin_fixture_test443().to_string(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        store.save().unwrap();
    }

    let res = app.clone().oneshot(req("GET", "/")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(content_type.starts_with("text/html"));
    let csp = res
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("connect-src 'self'"));
    assert!(csp.contains(xp_test_fixtures::primary_api_url()));
    assert!(csp.contains(xp_test_fixtures::secondary_api_url()));
    assert!(!csp.contains(xp_test_fixtures::url_tcp_origin_fixture_test443()));

    let html = body_text(res).await;
    let assets = extract_asset_paths_from_index_html(&html);
    assert!(!assets.is_empty());

    for asset in assets {
        let res = app.clone().oneshot(req("GET", &asset)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        if asset.ends_with(".js") {
            assert_eq!(content_type, "text/javascript; charset=utf-8");
        } else if asset.ends_with(".css") {
            assert_eq!(content_type, "text/css; charset=utf-8");
        }
    }

    let service_worker = app.clone().oneshot(req("GET", "/sw.js")).await.unwrap();
    assert!(
        service_worker
            .headers()
            .get("content-security-policy")
            .is_none()
    );
}

#[tokio::test]
#[ignore = "requires generated web/dist assets"]
async fn ui_serves_favicon_and_manifest() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);

    let cases = [
        ("/favicon.ico", "image/x-icon"),
        ("/xp-logo-bicolor.svg", "image/svg+xml"),
        ("/xp-logo-lockup-horizontal.svg", "image/svg+xml"),
        ("/xp-logo-lockup-horizontal-inverse.svg", "image/svg+xml"),
        ("/safari-pinned-tab.svg", "image/svg+xml"),
        ("/favicon-16x16.png", "image/png"),
        ("/favicon-32x32.png", "image/png"),
        ("/apple-touch-icon.png", "image/png"),
        ("/android-chrome-192x192.png", "image/png"),
        ("/android-chrome-512x512.png", "image/png"),
        ("/android-chrome-192x192-maskable.png", "image/png"),
        ("/android-chrome-512x512-maskable.png", "image/png"),
        ("/xp-mark.png", "image/png"),
        (
            "/site.webmanifest",
            "application/manifest+json; charset=utf-8",
        ),
    ];

    for (path, expected_content_type) in cases {
        let res = app.clone().oneshot(req("GET", path)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "expected {path} to be served");

        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            content_type, expected_content_type,
            "unexpected content-type for {path}"
        );

        let bytes = body_bytes(res).await;
        assert!(!bytes.is_empty(), "expected {path} to return a body");
    }
}

struct SubscriptionFixtures {
    subscription_token: String,
    membership_key: String,
    user_id: String,
    node_id: String,
    endpoint_id: String,
    endpoint_tag: String,
    ss2022_password: String,
}

async fn setup_subscription_fixtures(tmp: &TempDir, app: &axum::Router) -> SubscriptionFixtures {
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .expect("cluster ca key pem");

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let user = body_json(res).await;
    let user_id = user["user_id"].as_str().unwrap().to_string();
    let subscription_token = user["subscription_token"].as_str().unwrap().to_string();
    let credential_epoch = user
        .get("credential_epoch")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap().to_string();

    let meta: Ss2022EndpointMeta =
        serde_json::from_value(endpoint["meta"].clone()).expect("ss2022 endpoint meta");

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id.clone()
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    drop(res);

    // Derive SS password deterministically (per-user secret, per-endpoint full string).
    let user_psk_b64 = crate::credentials::derive_ss2022_user_psk_b64(
        &cluster_ca_key_pem,
        &user_id,
        credential_epoch,
    )
    .expect("derive ss2022 user_psk");
    let password = ss2022_password(&meta.server_psk_b64, &user_psk_b64);

    let membership_key = membership_key(&user_id, &endpoint_id);

    SubscriptionFixtures {
        subscription_token,
        membership_key,
        user_id,
        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
        endpoint_id,
        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture569().to_owned(),
        ss2022_password: password,
    }
}

#[tokio::test]
async fn unauthorized_admin_returns_401_with_error_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let res = app.oneshot(req("GET", "/api/admin/nodes")).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "unauthorized");
    assert!(!json["error"]["message"].as_str().unwrap().is_empty());
    assert!(json["error"]["details"].is_object());
}

#[tokio::test]
async fn login_token_jwt_can_access_admin_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let meta = ClusterMetadata::load(tmp.path()).unwrap();

    let token_id = crate::id::new_ulid_string();
    let now = chrono::Utc::now();
    let secret = test_admin_token_hash();
    let jwt = crate::login_token::issue_login_token_jwt(&meta.cluster_id, &token_id, now, &secret);

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/admin/alerts")
                .header(header::AUTHORIZATION, format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn expired_login_token_jwt_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let meta = ClusterMetadata::load(tmp.path()).unwrap();

    let token_id = crate::id::new_ulid_string();
    let now = chrono::Utc::now();
    let issued_at =
        now - chrono::Duration::seconds(crate::login_token::LOGIN_TOKEN_TTL_SECONDS + 1);
    let secret = test_admin_token_hash();
    let jwt =
        crate::login_token::issue_login_token_jwt(&meta.cluster_id, &token_id, issued_at, &secret);

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/admin/alerts")
                .header(header::AUTHORIZATION, format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn internal_client_write_requires_admin_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req("POST", "/api/admin/_internal/raft/client-write"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn internal_endpoint_canary_probe_requires_internal_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/_internal/endpoint-canary-probe")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", TEST_ADMIN_TOKEN),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "endpoint_id": "ep1",
                        "url": "http://127.0.0.1:1/generate_204",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn internal_mihomo_resource_policy_requires_internal_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req(
            "GET",
            "/api/admin/_internal/nodes/mihomo-resource-policy/local",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn repository_history_query_preserves_local_metadata_and_bounds_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            "/api/admin/history-repository?start_unix_seconds=1&end_unix_seconds=2&page_size=10",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["completeness"], "local_only");
    assert!(body["coverage"].is_object());
    assert!(body["watermarks"].is_array());
    assert!(body["gaps"].is_array());
    assert_eq!(body["clock_skew_seconds"], 0);
    assert_eq!(body["records"], json!([]));

    let invalid = app
        .clone()
        .oneshot(req_authed(
            "GET",
            "/api/admin/history-repository?start_unix_seconds=2&end_unix_seconds=1&page_size=1001",
        ))
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    let invalid_cursor = app
        .clone()
        .oneshot(req_authed(
            "GET",
            concat!(
                "/api/admin/history-repository?start_unix_seconds=1&end_unix_seconds=2",
                "&page_size=10&page_cursor=not-a-cursor",
            ),
        ))
        .await
        .unwrap();
    assert_eq!(invalid_cursor.status(), StatusCode::BAD_REQUEST);

    let invalid_subject = app
        .oneshot(req_authed(
            "GET",
            concat!(
                "/api/admin/history-repository?start_unix_seconds=1&end_unix_seconds=2",
                "&page_size=10&subject_node_id=",
            ),
        ))
        .await
        .unwrap();
    assert_eq!(invalid_subject.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn repository_membership_is_raft_backed_and_reports_local_runtime() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let nodes = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(nodes.status(), StatusCode::OK);
    let node_id = body_json(nodes).await["items"][0]["node_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let membership = json!({
        "node_ids": [node_id],
    });
    let updated = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            "/api/admin/history-repositories",
            membership,
        ))
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    assert_eq!(
        body_json(updated).await["members"][0]["identity"]["node_id"],
        node_id
    );

    let forged_ready = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            "/api/admin/history-repositories",
            json!({
                "node_ids": [node_id],
                "lifecycle": "ready",
                "catch_up_completed_at": 1,
                "ready_at": 301,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(forged_ready.status(), StatusCode::BAD_REQUEST);

    let status = app
        .oneshot(req_authed("GET", "/api/admin/history-repositories"))
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    let status = body_json(status).await;
    assert_eq!(status["configured"], true);
    assert_eq!(status["partial"], false);
    assert_eq!(status["items"][0]["member"]["lifecycle"], "syncing");
    assert!(status["items"][0]["runtime"].is_object());
}

#[tokio::test]
async fn internal_repository_sync_rejects_an_unpinned_sender_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let router = app(&tmp);
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .unwrap();
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&[37; 32]);
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
    let identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from(cluster.node_id.clone()).unwrap(),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).unwrap(),
        X25519PublicKey::from_bytes([38; 32]).unwrap(),
    )
    .unwrap();
    let segment = CanonicalSegment::new(
        cluster.cluster_id.clone(),
        Cursor::new(cluster.node_id.clone(), 1, "runtime", 0).unwrap(),
        vec![SyncRecord::new(
            cluster.node_id.clone(),
            cluster.node_id.clone(),
            "runtime.v1",
            1,
            b"record".to_vec(),
            b"payload".to_vec(),
            false,
        )],
        None,
        now,
        now,
    )
    .unwrap()
    .sign(&signing_key)
    .unwrap();
    let wire = segment.wire_bytes().unwrap();
    let body = json!({
        "identity": identity,
        "wire_base64": URL_SAFE_NO_PAD.encode(&wire),
        "canonical_len": wire.len(),
    })
    .to_string();
    let uri: Uri = "/api/admin/_internal/history-repository/sync"
        .parse()
        .unwrap();
    let context = crate::internal_auth::RequestContext::now(
        crate::internal_auth::InternalRoute::MeshV2,
        &cluster.cluster_id,
        &cluster.node_id,
        &cluster.node_id,
        new_ulid_string(),
    );
    let mut headers = axum::http::HeaderMap::new();
    crate::internal_auth::sign_request_v2(
        &ca_key_pem,
        &ca_pem,
        &Method::POST,
        &uri,
        Some("application/json"),
        body.as_bytes(),
        &context,
        &mut headers,
    )
    .unwrap();
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    request.headers_mut().extend(headers);
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn patch_node_rejects_node_meta_but_allows_quota_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let meta = ClusterMetadata::load(tmp.path()).unwrap();

    let uri = format!("/api/admin/nodes/{}", meta.node_id);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &uri,
            json!({ "node_name": "evil" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");

    let res = app.clone().oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["node_name"], "node-1");

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &uri,
            json!({ "quota_reset": { "policy": "unlimited" } }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["quota_reset"]["policy"], "unlimited");
}

#[tokio::test]
async fn admin_get_node_includes_egress_probe_summary_when_present() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let meta = ClusterMetadata::load(tmp.path()).unwrap();

    {
        let mut store = store.lock().await;
        store.state_mut().node_egress_probes.insert(
            meta.node_id.clone(),
            sample_node_egress_probe(NodeSubscriptionRegion::Taiwan),
        );
    }

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{}", meta.node_id),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["egress_probe"]["subscription_region"], "taiwan");
    assert_eq!(json["egress_probe"]["country_code"], "TW");
    assert_eq!(json["egress_probe"]["selected_public_ip"], "203.0.113.30");
    assert_eq!(json["egress_probe"]["geo_city"], "Taipei");
    assert_eq!(json["egress_probe"]["geo_operator"], "ExampleNet");
    assert_eq!(json["egress_probe"]["stale"], false);
}

#[tokio::test]
async fn delete_node_rejects_a_desired_node_absent_from_raft_membership() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    {
        let mut store = store.lock().await;
        store.upsert_node(node.clone()).unwrap();
    }

    let uri = format!("/api/admin/nodes/{}", node.node_id);
    let res = app
        .clone()
        .oneshot(req_authed("DELETE", &uri))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "conflict");

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let items = json["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|n| n["node_id"].as_str().unwrap() == node.node_id)
    );
}

#[tokio::test]
async fn delete_node_rejects_if_endpoints_exist() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    {
        let mut store = store.lock().await;
        store.upsert_node(node.clone()).unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node.node_id.clone(),
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let uri = format!("/api/admin/nodes/{}", node.node_id);
    let res = app
        .clone()
        .oneshot(req_authed("DELETE", &uri))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "conflict");

    let res = app.clone().oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn get_node_delete_preview_lists_referenced_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    let endpoint = {
        let mut store = store.lock().await;
        store.upsert_node(node.clone()).unwrap();
        store
            .create_endpoint(
                node.node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap()
    };

    let uri = format!("/api/admin/nodes/{}/delete-preview", node.node_id);
    let res = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["node_id"], json!(node.node_id));
    assert_eq!(json["endpoints"].as_array().unwrap().len(), 1);
    assert_eq!(
        json["endpoints"][0]["endpoint_id"],
        json!(endpoint.endpoint_id)
    );
    assert_eq!(json["endpoints"][0]["tag"], json!(endpoint.tag));
    assert_eq!(
        json["endpoints"][0]["kind"],
        json!("ss2022_2022_blake3_aes_128_gcm")
    );
    assert_eq!(json["endpoints"][0]["port"], json!(8388));
}

#[tokio::test]
async fn delete_node_with_confirmed_endpoint_cleanup_rejects_absent_raft_member() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    let endpoint = {
        let mut store = store.lock().await;
        store.upsert_node(node.clone()).unwrap();
        store
            .create_endpoint(
                node.node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap()
    };

    let uri = format!(
        "/api/admin/nodes/{}?delete_endpoints=true&expected_endpoint_ids={}",
        node.node_id, endpoint.endpoint_id
    );
    let res = app
        .clone()
        .oneshot(req_authed("DELETE", &uri))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "conflict");

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert!(
        json["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["node_id"] == json!(node.node_id))
    );

    let endpoint_uri = format!("/api/admin/endpoints/{}", endpoint.endpoint_id);
    let res = app.oneshot(req_authed("GET", &endpoint_uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert!(drain_reconcile_requests(&mut rx).is_empty());
}

#[tokio::test]
async fn delete_node_with_confirmed_endpoint_cleanup_rejects_stale_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    let endpoint = {
        let mut store = store.lock().await;
        store.upsert_node(node.clone()).unwrap();
        store
            .create_endpoint(
                node.node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap()
    };

    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let node_raft_id = raft_node_id_from_ulid(&node.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    nodes.insert(
        node_raft_id,
        RaftNodeMeta {
            name: node.node_name.clone(),
            api_base_url: xp_test_fixtures::service_fixture571().to_owned(),
            raft_endpoint: node.api_base_url.clone(),
        },
    );
    let membership = openraft::Membership::new(
        vec![std::collections::BTreeSet::from([raft_id, node_raft_id])],
        nodes,
    );
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = watch::channel(metrics);
    let raft: Arc<dyn crate::raft::app::RaftFacade> = Arc::new(PanickingRaft {
        inner: LocalRaft::new(store.clone(), rx),
        panic_on_add_learner: false,
        panic_on_change_membership: true,
        hang_on_change_membership: false,
    });
    let app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store,
        raft,
        ReconcileHandle::noop(),
    );

    let uri = format!(
        "/api/admin/nodes/{}?delete_endpoints=true&expected_endpoint_ids=stale-preview",
        node.node_id
    );
    let res = app
        .clone()
        .oneshot(req_authed("DELETE", &uri))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "conflict");

    let endpoint_uri = format!("/api/admin/endpoints/{}", endpoint.endpoint_id);
    let res = app.oneshot(req_authed("GET", &endpoint_uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn delete_node_with_confirmed_endpoint_cleanup_rejects_removed_preview_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    {
        let mut store = store.lock().await;
        store.upsert_node(node.clone()).unwrap();
    }

    let uri = format!(
        "/api/admin/nodes/{}?delete_endpoints=true&expected_endpoint_ids=already-removed",
        node.node_id
    );
    let res = app
        .clone()
        .oneshot(req_authed("DELETE", &uri))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "conflict");

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{}", node.node_id),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn delete_node_rejects_local_node() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let meta = ClusterMetadata::load(tmp.path()).unwrap();

    let uri = format!("/api/admin/nodes/{}", meta.node_id);
    let res = app
        .clone()
        .oneshot(req_authed("DELETE", &uri))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn cluster_info_is_single_node_leader_and_ids_present() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app.oneshot(req("GET", "/api/cluster/info")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    let node_id = json["node_id"].as_str().unwrap();
    let cluster_id = json["cluster_id"].as_str().unwrap();
    let meta = ClusterMetadata::load(tmp.path()).unwrap();
    assert!(is_ulid_string(node_id));
    assert_eq!(cluster_id, meta.cluster_id);
    assert_eq!(node_id, meta.node_id);
    assert_eq!(json["role"], "leader");
    assert_eq!(json["term"], 1);
    assert_eq!(json["leader_api_base_url"], meta.api_base_url);
}

#[tokio::test]
async fn runtime_policy_requires_admin_auth_and_returns_only_canonical_origins() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let unauthorized = app
        .clone()
        .oneshot(req("GET", "/api/admin/console/runtime-policy"))
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .oneshot(req_authed("GET", "/api/admin/console/runtime-policy"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert!(body["policy_id"].as_str().unwrap().starts_with("rcp-"));
    assert!(body["cluster_id"].as_str().is_some());
    assert!(body["issued_at"].as_str().is_some());
    assert!(body["expires_at"].as_str().is_some());
    assert_eq!(body["api_origins"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["api_origins"][0],
        xp_test_fixtures::url_loopback62416()
    );
    assert_eq!(body["node_states"][0]["state"], "allowed");
    assert!(body.get("node_name").is_none());
    assert!(body.get("access_host").is_none());
}
#[tokio::test]
async fn join_token_endpoint_returns_decodable_token() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/cluster/join-tokens",
            json!({ "ttl_seconds": 900 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let token = json["join_token"].as_str().unwrap();

    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(token, chrono::Utc::now()).unwrap();
    let meta = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_key_pem = meta.read_cluster_ca_key_pem(tmp.path()).unwrap().unwrap();
    decoded.validate_one_time_secret(&ca_key_pem).unwrap();
    assert_eq!(decoded.cluster_id, meta.cluster_id);
    assert_eq!(decoded.leader_api_base_url, meta.api_base_url);
}

#[tokio::test]
async fn cluster_join_returns_cluster_ca_key_pem_when_leader_has_it() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/cluster/join-tokens",
            json!({ "ttl_seconds": 900 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let join_token = json["join_token"].as_str().unwrap().to_string();
    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let expected_node_id = decoded.token_id.clone();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&expected_node_id).unwrap();

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "join_token": join_token,
                        "node_name": "node-2",
                        "access_host": "example.com",
                        "api_base_url": "https://node-2.internal:8443",
                        "csr_pem": csr.csr_pem,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    assert_eq!(json["node_id"], expected_node_id);
    assert!(!json["signed_cert_pem"].as_str().unwrap().is_empty());
    assert!(!json["cluster_ca_pem"].as_str().unwrap().is_empty());

    let key_pem = json["cluster_ca_key_pem"].as_str().unwrap();
    assert!(key_pem.starts_with("-----BEGIN"));

    let meta = ClusterMetadata::load(tmp.path()).unwrap();
    let expected_key_pem = meta
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .expect("expected bootstrap node to have a CA key");

    let got_hash = hex::encode(Sha256::digest(key_pem.as_bytes()));
    let expected_hash = hex::encode(Sha256::digest(expected_key_pem.as_bytes()));
    assert_eq!(got_hash, expected_hash);
}

#[tokio::test]
async fn cluster_join_rejects_invalid_token_node_id_with_json_error() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let meta = ClusterMetadata::load(tmp.path()).unwrap();
    let cluster_ca_pem = meta.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = meta.read_cluster_ca_key_pem(tmp.path()).unwrap().unwrap();
    let join_token = issue_signed_join_token_for_tests(
        &meta.cluster_id,
        &meta.api_base_url,
        &cluster_ca_pem,
        &cluster_ca_key_pem,
        "not-a-ulid",
    );
    let csr =
        crate::cluster_identity::generate_node_keypair_and_csr("01JTESTTOKENID000000000000000")
            .unwrap();

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "join_token": join_token,
                        "node_name": "node-2",
                        "access_host": "example.com",
                        "api_base_url": "https://node-2.internal:8443",
                        "csr_pem": csr.csr_pem,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid ulid"),
        "unexpected error: {}",
        body["error"]["message"].as_str().unwrap()
    );

    let store = store.lock().await;
    assert!(store.get_node("not-a-ulid").is_none());
}

#[tokio::test]
async fn cluster_join_rejects_non_https_api_base_url_before_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/cluster/join-tokens",
            json!({ "ttl_seconds": 900 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let join_token = json["join_token"].as_str().unwrap().to_string();

    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "join_token": join_token,
                        "node_name": "node-2",
                        "access_host": "example.com",
                        "api_base_url": "http://node-2.internal:8443",
                        "csr_pem": csr.csr_pem,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["error"]["message"], "api_base_url must use https");

    let store = store.lock().await;
    assert!(store.get_node(&decoded.token_id).is_none());
}

#[tokio::test]
async fn cluster_join_returns_json_error_when_add_learner_panics() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));
    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    let membership =
        openraft::Membership::new(vec![std::collections::BTreeSet::from([raft_id])], nodes);
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = watch::channel(metrics);
    let raft: Arc<dyn crate::raft::app::RaftFacade> = Arc::new(PanickingRaft {
        inner: LocalRaft::new(store.clone(), rx),
        panic_on_add_learner: true,
        panic_on_change_membership: false,
        hang_on_change_membership: false,
    });
    let app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store.clone(),
        raft,
        ReconcileHandle::noop(),
    );
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/cluster/join-tokens",
            json!({ "ttl_seconds": 900 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let join_token = json["join_token"].as_str().unwrap().to_string();

    let decoded =
        crate::cluster_identity::JoinToken::decode_and_validate(&join_token, chrono::Utc::now())
            .unwrap();
    let csr = crate::cluster_identity::generate_node_keypair_and_csr(&decoded.token_id).unwrap();

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "join_token": join_token,
                        "node_name": "node-2",
                        "access_host": "example.com",
                        "api_base_url": "https://node-2.internal:8443",
                        "csr_pem": csr.csr_pem,
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "internal");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("join add_learner failed: raft add_learner panicked"),
        "unexpected error: {}",
        body["error"]["message"].as_str().unwrap()
    );
    let store = store.lock().await;
    assert!(store.get_node(&decoded.token_id).is_some());
    assert_eq!(
        store.state().join_sessions[&decoded.token_id].status,
        crate::join_session::JoinSessionStatus::Reserved
    );
}
#[tokio::test]
async fn delete_node_stops_before_membership_when_voter_capability_is_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let extra_node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::service_fixture572().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    {
        let mut locked = store.lock().await;
        locked.upsert_node(extra_node.clone()).unwrap();
    }

    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let extra_raft_id = raft_node_id_from_ulid(&extra_node.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    nodes.insert(
        extra_raft_id,
        RaftNodeMeta {
            name: extra_node.node_name.clone(),
            api_base_url: xp_test_fixtures::service_fixture573().to_owned(),
            raft_endpoint: extra_node.api_base_url.clone(),
        },
    );
    let membership = openraft::Membership::new(
        vec![std::collections::BTreeSet::from([raft_id, extra_raft_id])],
        nodes,
    );
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = watch::channel(metrics);
    let raft: Arc<dyn crate::raft::app::RaftFacade> = Arc::new(PanickingRaft {
        inner: LocalRaft::new(store.clone(), rx),
        panic_on_add_learner: false,
        panic_on_change_membership: true,
        hang_on_change_membership: false,
    });
    let app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store.clone(),
        raft,
        ReconcileHandle::noop(),
    );

    let uri = format!("/api/admin/nodes/{}", extra_node.node_id);
    let res = app.oneshot(req_authed("DELETE", &uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "staged_join_capability_unavailable");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("retained voter"), "unexpected: {message}");
    assert!(
        message.contains("--confirmed-unreachable"),
        "must point at its only escape hatch: {message}"
    );

    let store = store.lock().await;
    assert!(store.get_node(&extra_node.node_id).is_some());
}

#[tokio::test]
async fn delete_node_does_not_start_timeout_before_voter_capability_barrier() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let extra_node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_extra_node().to_owned(),
        access_host: xp_test_fixtures::label_empty().to_owned(),
        api_base_url: xp_test_fixtures::service_fixture572().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    {
        let mut locked = store.lock().await;
        locked.upsert_node(extra_node.clone()).unwrap();
    }

    let raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let extra_raft_id = raft_node_id_from_ulid(&extra_node.node_id).unwrap();
    let mut metrics = openraft::RaftMetrics::new_initial(raft_id);
    metrics.current_term = 1;
    metrics.state = openraft::ServerState::Leader;
    metrics.current_leader = Some(raft_id);
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    nodes.insert(
        extra_raft_id,
        RaftNodeMeta {
            name: extra_node.node_name.clone(),
            api_base_url: xp_test_fixtures::service_fixture573().to_owned(),
            raft_endpoint: extra_node.api_base_url.clone(),
        },
    );
    let membership = openraft::Membership::new(
        vec![std::collections::BTreeSet::from([raft_id, extra_raft_id])],
        nodes,
    );
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = watch::channel(metrics);
    let raft: Arc<dyn crate::raft::app::RaftFacade> = Arc::new(PanickingRaft {
        inner: LocalRaft::new(store.clone(), rx),
        panic_on_add_learner: false,
        panic_on_change_membership: false,
        hang_on_change_membership: true,
    });
    let app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store.clone(),
        raft,
        ReconcileHandle::noop(),
    );

    let uri = format!("/api/admin/nodes/{}", extra_node.node_id);
    let res = app.oneshot(req_authed("DELETE", &uri)).await.unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "staged_join_capability_unavailable");

    let store = store.lock().await;
    assert!(store.get_node(&extra_node.node_id).is_some());
}

#[tokio::test]
async fn create_user_then_list_contains_it() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let create = req_authed_json(
        "POST",
        "/api/admin/users",
        json!({
          "display_name": "alice"
        }),
    );
    let res = app.clone().oneshot(create).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    let res = app
        .oneshot(req_authed("GET", "/api/admin/users"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let items = listed["items"].as_array().unwrap();
    assert!(items.iter().any(|u| u["user_id"] == user_id));
}

#[tokio::test]
async fn nodes_runtime_list_marks_unreachable_remote_nodes_as_partial() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    {
        let mut store = store.lock().await;
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_b().to_owned(),
                node_name: xp_test_fixtures::label_remote_a().to_owned(),
                access_host: xp_test_fixtures::host_fixture575().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback1().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes/runtime"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let body = body_json(res).await;
    assert_eq!(body["partial"], Value::Bool(true));
    let unreachable = body["unreachable_nodes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        unreachable
            .iter()
            .any(|value| value.as_str() == Some(xp_test_fixtures::identifier_ulid_b()))
    );
}

#[tokio::test]
async fn node_runtime_detail_contains_components_slots_and_events() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let node_id = listed["items"][0]["node_id"]
        .as_str()
        .expect("node id")
        .to_string();

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/runtime"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let body = body_json(res).await;
    let components = body["components"].as_array().cloned().unwrap_or_default();
    assert!(!components.is_empty());
    assert!(components.iter().any(|item| item["component"] == "xp"));
    assert!(components.iter().any(|item| item["component"] == "xray"));
    assert!(
        components
            .iter()
            .any(|item| item["component"] == "cloudflared")
    );
    assert!(
        body.get("ingress_runtime")
            .and_then(Value::as_object)
            .is_some_and(valid_ingress_runtime)
    );
    assert_eq!(
        body["recent_slots"].as_array().map(|x| x.len()),
        Some(7 * 24 * 2)
    );
    assert!(body.get("events").is_some());
}

#[tokio::test]
async fn put_user_node_quota_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    // Deprecated: static per-user node quotas are no longer editable.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/node-quotas/{node_id}"),
            json!({
              "quota_limit_bytes": 456
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::GONE);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "gone");
}

#[tokio::test]
async fn put_user_node_weight_then_list_returns_it() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    // Create user.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    // Bootstrap node exists.
    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    // Put node weight.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/node-weights/{node_id}"),
            json!({
              "weight": 200
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["node_id"], node_id);
    assert_eq!(updated["weight"], 200);

    // List should contain the updated weight.
    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/node-weights"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let items = json["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["node_id"] == node_id && i["weight"] == 200)
    );
}

#[tokio::test]
async fn quota_policy_node_weight_rows_supports_implicit_zero_and_explicit_weight() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    // Create user.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    // Bootstrap node exists.
    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    // Create endpoint on node.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8488
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap().to_string();

    // Grant access (membership-only hard cut).
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id.clone()
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Missing stored weight should be surfaced as implicit_zero/editor_weight=0.
    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/quota-policy/nodes/{node_id}/weight-rows"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let rows = body_json(res).await;
    let items = rows["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["user_id"], user_id);
    assert_eq!(items[0]["source"], "implicit_zero");
    assert_eq!(items[0]["editor_weight"], 0);
    assert!(items[0].get("stored_weight").is_none());
    assert_eq!(items[0]["endpoint_ids"][0], endpoint_id);

    // Persist explicit weight and ensure readback is explicit.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/node-weights/{node_id}"),
            json!({ "weight": 4321 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/quota-policy/nodes/{node_id}/weight-rows"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let rows = body_json(res).await;
    let items = rows["items"].as_array().unwrap();
    assert_eq!(items[0]["source"], "explicit");
    assert_eq!(items[0]["stored_weight"], 4321);
    assert_eq!(items[0]["editor_weight"], 4321);
}

#[tokio::test]
async fn quota_policy_node_weight_rows_requires_admin_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req(
            "GET",
            "/api/admin/quota-policy/nodes/node-1/weight-rows",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn quota_policy_global_weight_rows_supports_implicit_default_and_explicit_weight() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            "/api/admin/quota-policy/global-weight-rows",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let rows = body_json(res).await;
    let items = rows["items"].as_array().unwrap();
    let row = items
        .iter()
        .find(|item| item["user_id"] == user_id)
        .expect("global row must exist for created user");
    assert_eq!(row["source"], "implicit_default");
    assert_eq!(row["editor_weight"], 100);
    assert!(row.get("stored_weight").is_none());

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/quota-policy/global-weight-rows/{user_id}"),
            json!({ "weight": 4321 }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req_authed(
            "GET",
            "/api/admin/quota-policy/global-weight-rows",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let rows = body_json(res).await;
    let items = rows["items"].as_array().unwrap();
    let row = items
        .iter()
        .find(|item| item["user_id"] == user_id)
        .expect("global row must exist for created user");
    assert_eq!(row["source"], "explicit");
    assert_eq!(row["stored_weight"], 4321);
    assert_eq!(row["editor_weight"], 4321);
}

#[tokio::test]
async fn quota_policy_node_policy_defaults_to_inherit_and_can_update() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/quota-policy/nodes/{node_id}/policy"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let policy = body_json(res).await;
    assert_eq!(policy["node_id"], node_id);
    assert_eq!(policy["inherit_global"], true);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/quota-policy/nodes/{node_id}/policy"),
            json!({ "inherit_global": false }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let policy = body_json(res).await;
    assert_eq!(policy["inherit_global"], false);

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/quota-policy/nodes/{node_id}/policy"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let policy = body_json(res).await;
    assert_eq!(policy["inherit_global"], false);
}

#[tokio::test]
async fn quota_policy_global_weight_rows_requires_admin_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req("GET", "/api/admin/quota-policy/global-weight-rows"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn create_endpoint_then_list_contains_it() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let create = req_authed_json(
        "POST",
        "/api/admin/endpoints",
        json!({
          "node_id": node_id,
          "kind": "ss2022_2022_blake3_aes_128_gcm",
          "port": 8388
        }),
    );
    let res = app.clone().oneshot(create).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .oneshot(req_authed("GET", "/api/admin/endpoints"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let items = listed["items"].as_array().unwrap();
    assert!(items.iter().any(|e| e["endpoint_id"] == endpoint_id));
}

#[tokio::test]
async fn patch_admin_node_updates_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node = nodes["items"][0].as_object().unwrap();
    let node_id = node["node_id"].as_str().unwrap();
    let original_node_name = node["node_name"].as_str().unwrap();
    let original_api_base_url = node["api_base_url"].as_str().unwrap();
    let original_access_host = node["access_host"].as_str().unwrap();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/nodes/{node_id}"),
            json!({
              "quota_reset": { "policy": "unlimited" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["node_id"], node_id);
    assert_eq!(updated["node_name"], original_node_name);
    assert_eq!(updated["access_host"], original_access_host);
    assert_eq!(updated["api_base_url"], original_api_base_url);
    assert_eq!(updated["quota_reset"]["policy"], "unlimited");
}

#[tokio::test]
async fn patch_admin_node_allows_quota_limit_bytes_update() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/nodes/{node_id}"),
            json!({
              "quota_limit_bytes": 456
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["node_id"], node_id);
    assert_eq!(updated["quota_limit_bytes"], 456);
}

#[tokio::test]
async fn patch_admin_node_rejects_quota_limit_bytes_when_reset_is_unlimited() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    // Unlimited reset is allowed when shared quota is disabled.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/nodes/{node_id}"),
            json!({
              "quota_reset": { "policy": "unlimited" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // But shared quota requires a finite cycle window.
    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/nodes/{node_id}"),
            json!({
              "quota_limit_bytes": 456
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn patch_admin_node_unknown_returns_404() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let node_id = new_ulid_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/nodes/{node_id}"),
            json!({
              "quota_reset": { "policy": "unlimited" }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");
}

#[tokio::test]
async fn admin_config_requires_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app.oneshot(req("GET", "/api/admin/config")).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "unauthorized");
}

#[tokio::test]
async fn admin_config_returns_safe_view_and_masks_token() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_authed("GET", "/api/admin/config"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    assert_eq!(json["bind"], "127.0.0.1:0");
    assert_eq!(json["xray_api_addr"], "127.0.0.1:10085");
    assert_eq!(json["node_name"], "node-1");
    assert_eq!(json["access_host"], "");
    assert_eq!(json["api_base_url"], "https://127.0.0.1:62416");
    assert_eq!(
        json["vless_https_canary_bind"],
        crate::config::DEFAULT_VLESS_CANARY_BIND
    );
    assert!(json.get("vless_https_canary_status").is_some());
    assert_eq!(json["quota_poll_interval_secs"], 10);
    assert_eq!(json["quota_auto_unban"], true);
    assert_eq!(json["mihomo_resource_allow_private_targets"], false);
    assert!(json.get("mihomo_delivery_mode").is_none());

    assert_eq!(json["admin_token_present"], true);
    assert_eq!(json["admin_token_masked"], "********");
    assert_ne!(json["admin_token_masked"], "testtoken");
}

#[tokio::test]
async fn admin_config_patch_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            "/api/admin/config",
            json!({
                "mihomo_delivery_mode": "provider"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn admin_mihomo_resource_policy_legacy_endpoint_is_retired() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let initial = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/mihomo/resource-policy"))
        .await
        .unwrap();
    assert_eq!(initial.status(), StatusCode::OK);
    assert_eq!(body_json(initial).await["allow_private_targets"], false);

    let updated = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            "/api/admin/mihomo/resource-policy",
            json!({ "allow_private_targets": true }),
        ))
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::GONE);
    assert_eq!(body_json(updated).await["error"]["code"], "gone");

    let config = app
        .oneshot(req_authed("GET", "/api/admin/config"))
        .await
        .unwrap();
    assert_eq!(config.status(), StatusCode::OK);
    assert_eq!(
        body_json(config).await["mihomo_resource_allow_private_targets"],
        false
    );
}

#[tokio::test]
async fn admin_node_mihomo_resource_policy_is_local_and_overridable() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let node_id = {
        let response = app
            .clone()
            .oneshot(req_authed("GET", "/api/admin/nodes"))
            .await
            .unwrap();
        body_json(response).await["items"][0]["node_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let path = format!("/api/admin/nodes/{node_id}/mihomo-resource-policy");

    let initial = app.clone().oneshot(req_authed("GET", &path)).await.unwrap();
    assert_eq!(initial.status(), StatusCode::OK);
    let initial = body_json(initial).await;
    assert_eq!(initial["source"], "deployment_default");
    assert_eq!(initial["effective_cidrs"], json!([]));

    let updated = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &path,
            json!({ "override_cidrs": ["192.168.50.7"] }),
        ))
        .await
        .unwrap();
    assert_eq!(updated.status(), StatusCode::OK);
    let updated = body_json(updated).await;
    assert_eq!(updated["source"], "override");
    assert_eq!(updated["effective_cidrs"], json!(["192.168.50.7/32"]));

    let invalid = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &path,
            json!({ "override_cidrs": ["192.0.2.0/24"] }),
        ))
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let deleted = app
        .oneshot(req_authed("DELETE", &format!("{path}/override")))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(body_json(deleted).await["source"], "deployment_default");
}

#[tokio::test]
async fn health_includes_vless_https_canary_view() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req("GET", "/api/health"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let canary = body
        .get("vless_https_canary")
        .expect("missing vless_https_canary field");
    assert_eq!(canary["enabled"], false);
}

#[tokio::test]
async fn admin_upgrade_status_requires_auth() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req("GET", "/api/admin/upgrade/status"))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_upgrade_status_recovers_persisted_job() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);
    let status = crate::upgrade_job::UpgradeJobStatus {
        state: crate::upgrade_job::UpgradeJobState::Succeeded,
        target_tag: Some("v0.2.0".to_string()),
        repo: Some("IvanLi-CN/xp".to_string()),
        started_at: Some("2026-07-04T00:00:00Z".to_string()),
        finished_at: Some("2026-07-04T00:01:00Z".to_string()),
        exit_code: Some(0),
        message: Some("upgrade completed".to_string()),
        updated_at: xp_test_fixtures::timestamp_at20240101_t093700_z().to_owned(),
    };
    crate::upgrade_job::write_status(tmp.path(), &status).unwrap();

    let res = app
        .oneshot(req_authed("GET", "/api/admin/upgrade/status"))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["status"]["state"], "succeeded");
    assert_eq!(body["status"]["target_tag"], "v0.2.0");
}

#[tokio::test]
async fn admin_status_events_requires_auth() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req("GET", "/api/admin/status/events"))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_upgrade_start_rejects_active_job() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);
    let status = crate::upgrade_job::UpgradeJobStatus {
        state: crate::upgrade_job::UpgradeJobState::Running,
        target_tag: Some("v0.2.0".to_string()),
        repo: Some("IvanLi-CN/xp".to_string()),
        started_at: Some("2026-07-04T00:00:00Z".to_string()),
        finished_at: None,
        exit_code: None,
        message: Some("running".to_string()),
        updated_at: xp_test_fixtures::timestamp_at20240101_t093800_z().to_owned(),
    };
    crate::upgrade_job::write_status(tmp.path(), &status).unwrap();

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/upgrade/start",
            json!({ "target_tag": "v0.3.0" }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "upgrade_already_running");
}

#[tokio::test]
async fn admin_mihomo_redact_requires_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_json(
            "POST",
            "/api/admin/tools/mihomo/redact",
            json!({
                "source_kind": "text",
                "source": "vless://demo@example.com:443",
                "level": "credentials",
                "source_format": "raw",
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "unauthorized");
}

#[tokio::test]
async fn admin_mihomo_redact_text_mode_supports_base64_auto_decode() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let raw = "vless://12345678-1234-1234-1234-123456789abc@example.com:443?pbk=public_key_value&sid=0123456789abcdef#node\n";
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/tools/mihomo/redact",
            json!({
                "source_kind": "text",
                "source": encoded,
                "level": "credentials",
                "source_format": "auto",
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let redacted = json["redacted_text"].as_str().unwrap();
    assert!(redacted.contains("example.com:443"));
    assert!(!redacted.contains("12345678-1234-1234-1234-123456789abc"));
    assert!(!redacted.contains("public_key_value"));
    assert!(!redacted.contains("0123456789abcdef"));
}

#[tokio::test]
async fn admin_mihomo_redact_text_mode_maps_address_level_for_yaml() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/tools/mihomo/redact",
            json!({
                "source_kind": "text",
                "source": "server: edge.example.com\npassword: super-secret\n",
                "level": "credentials_and_address",
                "source_format": "yaml",
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let redacted = json["redacted_text"].as_str().unwrap();
    assert!(!redacted.contains("edge.example.com"));
    assert!(!redacted.contains("super-secret"));
}

#[tokio::test]
async fn admin_mihomo_redact_rejects_loopback_url_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/tools/mihomo/redact",
            json!({
                "source_kind": "url",
                "source": "http://127.0.0.1:18080/raw",
                "level": "credentials",
                "source_format": "auto",
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("public ip")
    );
}

#[tokio::test]
async fn patch_admin_user_updates_fields_preserves_token() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();
    let token = created["subscription_token"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/users/{user_id}"),
            json!({
              "display_name": "alice-2"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["user_id"], user_id);
    assert_eq!(updated["display_name"], "alice-2");
    assert_eq!(updated["quota_reset"]["policy"], "monthly");
    assert_eq!(updated["quota_reset"]["day_of_month"], 1);
    assert_eq!(updated["quota_reset"]["tz_offset_minutes"], 480);
    assert_eq!(updated["subscription_token"], token);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/users/{user_id}"),
            json!({
              "quota_reset": {
                "policy": "monthly",
                "day_of_month": 15,
                "tz_offset_minutes": 0
              }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["display_name"], "alice-2");
    assert_eq!(updated["quota_reset"]["policy"], "monthly");
    assert_eq!(updated["quota_reset"]["day_of_month"], 15);
    assert_eq!(updated["quota_reset"]["tz_offset_minutes"], 0);
}

#[tokio::test]
async fn patch_admin_user_allows_priority_tier_update() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/users/{user_id}"),
            json!({
              "priority_tier": "p1"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["user_id"], user_id);
    assert_eq!(updated["priority_tier"], "p1");
}

#[tokio::test]
async fn patch_admin_user_unknown_returns_404() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let user_id = new_ulid_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/users/{user_id}"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");
}

#[tokio::test]
async fn patch_managed_vless_rejects_reality_and_updates_canary_upstream() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "node.example.com").await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    {
        let mut store = store.lock().await;
        let mut endpoint = store.get_endpoint(&endpoint_id).unwrap();
        let mut meta = endpoint.meta.clone();
        meta["managed_default"] = Value::Bool(true);
        endpoint.meta = meta;
        DesiredStateCommand::UpsertEndpoint {
            endpoint,
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("system-managed")
    );

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "canary_upstream": {
                "url": " http://127.0.0.1:8080 ",
                "mode": "h2c"
              }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(
        updated["meta"]["canary_upstream"]["url"],
        "http://127.0.0.1:8080"
    );
    assert_eq!(updated["meta"]["canary_upstream"]["mode"], "h2c");
    assert_eq!(updated["meta"]["reality"]["dest"], "127.0.0.1:39043");
    assert_eq!(
        updated["meta"]["reality"]["server_names"][0],
        "node.example.com"
    );

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({ "canary_upstream": null }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["meta"].get("canary_upstream"), None);
}

#[tokio::test]
async fn patch_managed_vless_updates_accepted_authorities() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "node.example.com").await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    {
        let mut store = store.lock().await;
        let mut endpoint = store.get_endpoint(&endpoint_id).unwrap();
        let mut meta = endpoint.meta.clone();
        meta["managed_default"] = Value::Bool(true);
        endpoint.meta = meta;
        DesiredStateCommand::UpsertEndpoint {
            endpoint,
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "accepted_authorities": [
                "EDGE.EXAMPLE.COM.",
                "[2001:db8::1]",
                "edge.example.com:443"
              ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(
        updated["meta"]["accepted_authorities"],
        json!(["edge.example.com:443", "[2001:db8::1]:443"])
    );

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "accepted_authorities": null
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cleared = body_json(res).await;
    assert_eq!(cleared["meta"].get("accepted_authorities"), None);
}

#[tokio::test]
async fn patch_managed_vless_rejects_invalid_accepted_authorities() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "node.example.com").await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    {
        let mut store = store.lock().await;
        let mut endpoint = store.get_endpoint(&endpoint_id).unwrap();
        let mut meta = endpoint.meta.clone();
        meta["managed_default"] = Value::Bool(true);
        endpoint.meta = meta;
        DesiredStateCommand::UpsertEndpoint {
            endpoint,
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "accepted_authorities": [
                "https://edge.example.com:443",
                "localhost:"
              ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid accepted_authority")
    );
}

#[tokio::test]
async fn patch_managed_vless_rejects_canary_upstream_with_path_or_query() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "node.example.com").await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    {
        let mut store = store.lock().await;
        let mut endpoint = store.get_endpoint(&endpoint_id).unwrap();
        let mut meta = endpoint.meta.clone();
        meta["managed_default"] = Value::Bool(true);
        endpoint.meta = meta;
        DesiredStateCommand::UpsertEndpoint {
            endpoint,
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }

    for url in ["http://127.0.0.1:8080/app", "http://127.0.0.1:8080?fixed=1"] {
        let res = app
            .clone()
            .oneshot(req_authed_json(
                "PATCH",
                &format!("/api/admin/endpoints/{endpoint_id}"),
                json!({
                  "canary_upstream": {
                    "url": url,
                    "mode": "auto"
                  }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn create_vless_rejects_canary_upstream_for_unmanaged_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality(),
              "canary_upstream": {
                "url": "http://127.0.0.1:8080",
                "mode": "auto"
              }
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("managed VLESS")
    );
}

#[tokio::test]
async fn create_vless_rejects_accepted_authorities_for_unmanaged_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality(),
              "accepted_authorities": ["edge.example.com:443"]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("accepted_authorities")
    );
}

#[tokio::test]
async fn patch_unmanaged_vless_rejects_canary_upstream() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap();
    assert_eq!(created["meta"]["managed_default"], false);

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "canary_upstream": {
                "url": "http://127.0.0.1:8080",
                "mode": "auto"
              }
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("managed VLESS")
    );
}

#[tokio::test]
async fn patch_unmanaged_vless_rejects_accepted_authorities() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "accepted_authorities": ["edge.example.com:443"]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("accepted_authorities")
    );
}

#[tokio::test]
async fn patch_ss2022_rejects_accepted_authorities() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "accepted_authorities": ["edge.example.com:443"]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("accepted_authorities")
    );
}

#[tokio::test]
async fn patch_admin_endpoint_rejects_kind_mismatch_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "port": 8389,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn patch_admin_endpoint_unknown_returns_404() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    let endpoint_id = new_ulid_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");
}

#[tokio::test]
async fn patch_admin_endpoint_updates_node_id_preserves_meta() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let src_node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let dst_node_id = xp_test_fixtures::identifier_ulid_e().to_owned();
    {
        let mut store = store.lock().await;
        store.state_mut().nodes.insert(
            dst_node_id.clone(),
            Node {
                node_id: xp_test_fixtures::identifier_ulid_e().to_owned(),
                node_name: xp_test_fixtures::label_node2().to_owned(),
                access_host: xp_test_fixtures::host_fixture580().to_owned(),
                api_base_url: xp_test_fixtures::service_fixture581().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        store.save().unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": src_node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();
    let tag = created["tag"].as_str().unwrap().to_string();
    let meta = created["meta"].clone();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "node_id": dst_node_id.clone()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["endpoint_id"], endpoint_id);
    assert_eq!(updated["tag"], tag);
    assert_eq!(updated["node_id"], dst_node_id);
    assert_eq!(updated["port"], 443);
    assert_eq!(updated["meta"], meta);
}

#[tokio::test]
async fn patch_managed_vless_endpoint_node_move_recomputes_reality_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let src_node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let dst_node_id = xp_test_fixtures::identifier_ulid_e().to_owned();
    {
        let mut store = store.lock().await;
        store.state_mut().nodes.insert(
            dst_node_id.clone(),
            Node {
                node_id: xp_test_fixtures::identifier_ulid_e().to_owned(),
                node_name: xp_test_fixtures::label_node2().to_owned(),
                access_host: xp_test_fixtures::host_fixture580().to_owned(),
                api_base_url: xp_test_fixtures::service_fixture581().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        store.save().unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": src_node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    {
        let mut store = store.lock().await;
        let mut endpoint = store.get_endpoint(&endpoint_id).unwrap();
        let mut meta = endpoint.meta.clone();
        meta["managed_default"] = Value::Bool(true);
        endpoint.meta = meta;
        DesiredStateCommand::UpsertEndpoint {
            endpoint,
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "node_id": dst_node_id.clone()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["node_id"], dst_node_id);
    assert_eq!(
        updated["meta"]["reality"]["dest"],
        xp_test_fixtures::loopback_39043_address(),
    );
    assert_eq!(
        updated["meta"]["reality"]["server_names"],
        serde_json::json!([xp_test_fixtures::host_fixture580()]),
    );
    assert_eq!(
        updated["meta"]["reality"]["fingerprint"],
        xp_test_fixtures::endpoint_reality()["fingerprint"],
    );
}

#[tokio::test]
async fn patch_admin_endpoint_rejects_unknown_node_id() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "node_id": new_ulid_string()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn patch_admin_endpoint_rejects_port_conflict_on_target_node() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let src_node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let dst_node_id = xp_test_fixtures::identifier_ulid_e().to_owned();
    {
        let mut store = store.lock().await;
        store.state_mut().nodes.insert(
            dst_node_id.clone(),
            Node {
                node_id: xp_test_fixtures::identifier_ulid_e().to_owned(),
                node_name: xp_test_fixtures::label_node2().to_owned(),
                access_host: xp_test_fixtures::host_fixture580().to_owned(),
                api_base_url: xp_test_fixtures::service_fixture581().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        store.save().unwrap();
    }

    // Create an endpoint on the target node that reserves port 443.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": dst_node_id.clone(),
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 443
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Create another endpoint on the source node, also using port 443.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": src_node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let endpoint_id = created["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/endpoints/{endpoint_id}"),
            json!({
              "node_id": dst_node_id.clone()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "conflict");
}

#[tokio::test]
async fn put_user_access_with_missing_resources_returns_404_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    // Missing user.
    let missing_user_id = new_ulid_string();
    let create = req_authed_json(
        "PUT",
        &format!("/api/admin/users/{missing_user_id}/access"),
        json!({ "items": [] }),
    );
    let res = app.clone().oneshot(create).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");

    // Missing endpoint.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({ "display_name": "alice" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let user = body_json(res).await;
    let user_id = user["user_id"].as_str().unwrap();

    let create = req_authed_json(
        "PUT",
        &format!("/api/admin/users/{user_id}/access"),
        json!({
          "items": [{
            "endpoint_id": new_ulid_string()
          }]
        }),
    );
    let res = app.oneshot(create).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");
}

#[tokio::test]
async fn legacy_grant_groups_endpoints_return_404_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let requests = vec![
        req_authed("GET", "/api/admin/grant-groups"),
        req_authed_json(
            "POST",
            "/api/admin/grant-groups",
            json!({
              "group_name": "legacy",
              "members": []
            }),
        ),
        req_authed("GET", "/api/admin/grant-groups/legacy"),
        req_authed_json(
            "PUT",
            "/api/admin/grant-groups/legacy",
            json!({
              "members": []
            }),
        ),
        req_authed("DELETE", "/api/admin/grant-groups/legacy"),
    ];

    for req in requests {
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let json = body_json(res).await;
        assert_eq!(json["error"]["code"], "not_found");
    }
}

#[tokio::test]
async fn grants_endpoints_return_404_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({ "display_name": "alice" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let user = body_json(res).await;
    let user_id = user["user_id"].as_str().unwrap();

    let requests = vec![
        req_authed("GET", "/api/admin/grants"),
        req_authed_json("POST", "/api/admin/grants", json!({})),
        req_authed("GET", "/api/admin/grants/grant_legacy"),
        req_authed("DELETE", "/api/admin/grants/grant_legacy"),
        req_authed("GET", &format!("/api/admin/users/{user_id}/grants")),
        req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/grants"),
            json!({ "items": [] }),
        ),
    ];

    for req in requests {
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let json = body_json(res).await;
        assert_eq!(json["error"]["code"], "not_found");
    }
}

#[tokio::test]
async fn put_user_access_dedups_and_allows_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    let user = body_json(res).await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!(
                "/api/admin/users/{}/access",
                user["user_id"].as_str().unwrap()
            ),
            json!({
              "items": [{
                "endpoint_id": endpoint_id
              }, {
                "endpoint_id": endpoint_id
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let put = body_json(res).await;
    assert_eq!(put["created"], 1);
    assert_eq!(put["deleted"], 0);
    assert_eq!(put["items"].as_array().unwrap().len(), 1);
    assert_eq!(put["items"][0]["endpoint_id"], endpoint_id);
    assert_eq!(
        put["auto_assign_endpoint_kinds"],
        json!(["ss2022_2022_blake3_aes_128_gcm"])
    );

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!(
                "/api/admin/users/{}/access",
                user["user_id"].as_str().unwrap()
            ),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["items"].as_array().unwrap().len(), 1);
    assert_eq!(updated["items"][0]["endpoint_id"], endpoint_id);
    assert_eq!(updated["items"][0]["node_id"], node_id);
    assert_eq!(
        updated["auto_assign_endpoint_kinds"],
        json!(["ss2022_2022_blake3_aes_128_gcm"])
    );

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!(
                "/api/admin/users/{}/access",
                user["user_id"].as_str().unwrap()
            ),
            json!({ "items": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!(
                "/api/admin/users/{}/access",
                user["user_id"].as_str().unwrap()
            ),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let updated = body_json(res).await;
    assert_eq!(updated["items"].as_array().unwrap().len(), 0);
    assert_eq!(updated["auto_assign_endpoint_kinds"], json!([]));
}

#[tokio::test]
async fn user_access_auto_assigns_new_endpoint_for_matching_kind_only() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let create_user = |name: &'static str| {
        let app = app.clone();
        async move {
            let res = app
                .oneshot(req_authed_json(
                    "POST",
                    "/api/admin/users",
                    json!({ "display_name": name }),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            body_json(res).await["user_id"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let vless_user_id = create_user("vless-user").await;
    let ss_user_id = create_user("ss-user").await;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let vless_endpoint_id = body_json(res).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ss_endpoint_id = body_json(res).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_string();

    for (user_id, endpoint_id) in [
        (vless_user_id.as_str(), vless_endpoint_id.as_str()),
        (ss_user_id.as_str(), ss_endpoint_id.as_str()),
    ] {
        let res = app
            .clone()
            .oneshot(req_authed_json(
                "PUT",
                &format!("/api/admin/users/{user_id}/access"),
                json!({ "items": [{ "endpoint_id": endpoint_id }] }),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 8443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let new_vless_endpoint_id = body_json(res).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{vless_user_id}/access"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let vless_access = body_json(res).await;
    let vless_endpoint_ids = vless_access["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["endpoint_id"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        vless_endpoint_ids,
        std::collections::BTreeSet::from([
            vless_endpoint_id.as_str(),
            new_vless_endpoint_id.as_str()
        ])
    );
    assert_eq!(
        vless_access["auto_assign_endpoint_kinds"],
        json!(["vless_reality_vision_tcp"])
    );

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{ss_user_id}/access"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ss_access = body_json(res).await;
    assert_eq!(ss_access["items"].as_array().unwrap().len(), 1);
    assert_eq!(ss_access["items"][0]["endpoint_id"], json!(ss_endpoint_id));
    assert_eq!(
        ss_access["auto_assign_endpoint_kinds"],
        json!(["ss2022_2022_blake3_aes_128_gcm"])
    );
}

#[tokio::test]
async fn post_admin_endpoints_schedules_full_reconcile() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, _store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let res = app
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": "node-1",
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::Full]
    );
}

#[tokio::test]
async fn put_admin_user_access_schedules_full_reconcile() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let (user_id, endpoint_id) = {
        let mut store = store.lock().await;
        let user = store.create_user("alice".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                "node-1".to_string(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        (user.user_id, endpoint.endpoint_id)
    };

    let res = app
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::Full]
    );
}

#[tokio::test]
async fn put_admin_user_access_twice_schedules_full_reconcile() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let (user_id, endpoint_id) = {
        let mut store = store.lock().await;
        let user = store.create_user("alice".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                "node-1".to_string(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        (user.user_id, endpoint.endpoint_id)
    };

    // First apply (and drain its reconcile request).
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::Full]
    );

    let res = app
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::Full]
    );
}

#[tokio::test]
async fn post_rotate_shortid_schedules_rebuild_inbound() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let endpoint_id = {
        let mut store = store.lock().await;
        let endpoint = store
            .create_endpoint(
                "node-1".to_string(),
                EndpointKind::VlessRealityVisionTcp,
                443,
                json!({
                  "reality": xp_test_fixtures::endpoint_reality()
                }),
            )
            .unwrap();
        endpoint.endpoint_id
    };

    let res = app
        .oneshot(req_authed(
            "POST",
            &format!("/api/admin/endpoints/{endpoint_id}/rotate-shortid"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::RebuildInbound { endpoint_id }]
    );
}

#[tokio::test]
async fn delete_admin_endpoint_schedules_remove_inbound_then_full() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let (endpoint_id, tag) = {
        let mut store = store.lock().await;
        let endpoint = store
            .create_endpoint(
                "node-1".to_string(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        (endpoint.endpoint_id, endpoint.tag)
    };

    let res = app
        .oneshot(req_authed(
            "DELETE",
            &format!("/api/admin/endpoints/{endpoint_id}"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![
            ReconcileRequest::RemoveInbound { tag },
            ReconcileRequest::Full
        ]
    );
}

#[tokio::test]
async fn put_admin_user_access_empty_schedules_full_reconcile() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (app, store) = app_with(&tmp, ReconcileHandle::from_sender(tx));

    let (user_id, endpoint_id) = {
        let mut store = store.lock().await;
        let user = store.create_user("alice".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                "node-1".to_string(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        (user.user_id, endpoint.endpoint_id)
    };

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::Full]
    );

    let res = app
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({ "items": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    assert_eq!(
        drain_reconcile_requests(&mut rx),
        vec![ReconcileRequest::Full]
    );
}

#[cfg(any())]
#[tokio::test]
async fn grant_usage_includes_warning_fields() {
    #[derive(Debug, Default)]
    struct TestStatsService;

    #[tonic::async_trait]
    impl StatsService for TestStatsService {
        async fn get_stats(
            &self,
            request: tonic::Request<GetStatsRequest>,
        ) -> Result<tonic::Response<GetStatsResponse>, tonic::Status> {
            let req = request.into_inner();
            let value = if req.name.ends_with(">>>uplink") {
                100
            } else if req.name.ends_with(">>>downlink") {
                200
            } else {
                return Err(tonic::Status::not_found("missing stat"));
            };
            Ok(tonic::Response::new(GetStatsResponse {
                stat: Some(Stat {
                    name: req.name,
                    value,
                }),
            }))
        }

        async fn get_stats_online(
            &self,
            _request: tonic::Request<GetStatsRequest>,
        ) -> Result<tonic::Response<GetStatsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("get_stats_online"))
        }

        async fn query_stats(
            &self,
            _request: tonic::Request<QueryStatsRequest>,
        ) -> Result<tonic::Response<QueryStatsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("query_stats"))
        }

        async fn get_sys_stats(
            &self,
            _request: tonic::Request<SysStatsRequest>,
        ) -> Result<tonic::Response<SysStatsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("get_sys_stats"))
        }

        async fn get_stats_online_ip_list(
            &self,
            _request: tonic::Request<GetStatsRequest>,
        ) -> Result<tonic::Response<GetStatsOnlineIpListResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("get_stats_online_ip_list"))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let xray_api_addr = listener.local_addr().unwrap();
    let incoming = TcpListenerStream::new(listener);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(StatsServiceServer::new(TestStatsService::default()))
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    let mut config = test_config(tmp.path().to_path_buf());
    config.xray_api_addr = xray_api_addr;

    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();

    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));
    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let app = build_router(
        config.clone(),
        store,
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
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
    );

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice",
              "cycle_policy_default": "by_user",
              "cycle_day_of_month_default": 1
            }),
        ))
        .await
        .unwrap();
    let user = body_json(res).await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    let endpoint = body_json(res).await;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/grants",
            json!({
              "user_id": user["user_id"],
              "endpoint_id": endpoint["endpoint_id"],
              "quota_limit_bytes": 0,
              "cycle_policy": "inherit_user",
              "cycle_day_of_month": null,
              "note": null
            }),
        ))
        .await
        .unwrap();
    let grant = body_json(res).await;
    let grant_id = grant["grant_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/grants/{grant_id}/usage"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["grant_id"], grant_id);
    assert_eq!(json["used_bytes"], 300);
    let start = json["cycle_start_at"].as_str().unwrap();
    let end = json["cycle_end_at"].as_str().unwrap();
    let start = chrono::DateTime::parse_from_rfc3339(start).unwrap();
    let end = chrono::DateTime::parse_from_rfc3339(end).unwrap();
    assert!(end > start);
    assert_eq!(json["owner_node_id"], node_id);
    assert_eq!(json["desired_enabled"], true);
    assert_eq!(json["quota_banned"], false);
    assert!(json["quota_banned_at"].is_null());
    assert_eq!(json["effective_enabled"], true);
    assert!(json["warning"].is_null());

    let _ = shutdown_tx.send(());
}

#[cfg(any())]
#[tokio::test]
async fn grant_usage_warns_on_quota_mismatch() {
    #[derive(Debug, Default)]
    struct TestStatsService;

    #[tonic::async_trait]
    impl StatsService for TestStatsService {
        async fn get_stats(
            &self,
            request: tonic::Request<GetStatsRequest>,
        ) -> Result<tonic::Response<GetStatsResponse>, tonic::Status> {
            let req = request.into_inner();
            let value = if req.name.ends_with(">>>uplink") {
                100
            } else if req.name.ends_with(">>>downlink") {
                200
            } else {
                return Err(tonic::Status::not_found("missing stat"));
            };
            Ok(tonic::Response::new(GetStatsResponse {
                stat: Some(Stat {
                    name: req.name,
                    value,
                }),
            }))
        }

        async fn get_stats_online(
            &self,
            _request: tonic::Request<GetStatsRequest>,
        ) -> Result<tonic::Response<GetStatsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("get_stats_online"))
        }

        async fn query_stats(
            &self,
            _request: tonic::Request<QueryStatsRequest>,
        ) -> Result<tonic::Response<QueryStatsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("query_stats"))
        }

        async fn get_sys_stats(
            &self,
            _request: tonic::Request<SysStatsRequest>,
        ) -> Result<tonic::Response<SysStatsResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("get_sys_stats"))
        }

        async fn get_stats_online_ip_list(
            &self,
            _request: tonic::Request<GetStatsRequest>,
        ) -> Result<tonic::Response<GetStatsOnlineIpListResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("get_stats_online_ip_list"))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let xray_api_addr = listener.local_addr().unwrap();
    let incoming = TcpListenerStream::new(listener);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(StatsServiceServer::new(TestStatsService::default()))
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    let mut config = test_config(tmp.path().to_path_buf());
    config.xray_api_addr = xray_api_addr;

    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();

    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));
    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    let app = build_router(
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
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
    );

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice",
              "cycle_policy_default": "by_user",
              "cycle_day_of_month_default": 1
            }),
        ))
        .await
        .unwrap();
    let user = body_json(res).await;

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    let endpoint = body_json(res).await;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/grants",
            json!({
              "user_id": user["user_id"],
              "endpoint_id": endpoint["endpoint_id"],
              "quota_limit_bytes": 0,
              "cycle_policy": "inherit_user",
              "cycle_day_of_month": null,
              "note": null
            }),
        ))
        .await
        .unwrap();
    let grant = body_json(res).await;
    let grant_id = grant["grant_id"].as_str().unwrap();

    let banned_at = "2025-12-18T00:00:00Z".to_string();
    {
        let mut store = store.lock().await;
        store.set_quota_banned(grant_id, banned_at.clone()).unwrap();
    }

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/grants/{grant_id}/usage"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["grant_id"], grant_id);
    assert_eq!(json["desired_enabled"], true);
    assert_eq!(json["quota_banned"], true);
    assert_eq!(json["quota_banned_at"], banned_at);
    assert_eq!(json["effective_enabled"], false);
    assert_eq!(
        json["warning"],
        "quota enforced on owner node but desired state is still enabled"
    );

    let _ = shutdown_tx.send(());
}

#[tokio::test]
async fn subscription_endpoint_does_not_require_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let token = setup_subscription_fixtures(&tmp, &app)
        .await
        .subscription_token;

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=raw")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
}

#[tokio::test]
async fn subscription_default_base64_decodes_to_subscription_text_and_content_type() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let token = setup_subscription_fixtures(&tmp, &app)
        .await
        .subscription_token;

    let res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{token}")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    let base64_body = body_text(res).await;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(base64_body.trim())
        .unwrap();
    let decoded_text = String::from_utf8(decoded).unwrap();
    assert!(decoded_text.ends_with('\n'));
    assert!(
        decoded_text.contains("ss://") || decoded_text.contains("vless://"),
        "expected decoded subscription text to contain at least one proxy uri"
    );

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=raw")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    let raw_body = body_text(res).await;

    assert!(raw_body.ends_with('\n'));
    assert!(
        raw_body.contains("ss://") || raw_body.contains("vless://"),
        "expected raw subscription text to contain at least one proxy uri"
    );
}

#[tokio::test]
async fn subscription_format_clash_returns_yaml_with_proxies() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let token = setup_subscription_fixtures(&tmp, &app)
        .await
        .subscription_token;

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=clash")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/yaml; charset=utf-8"
    );
    let body = body_text(res).await;
    let yaml: YamlValue = serde_yaml::from_str(&body).unwrap();

    let proxies = yaml.get("proxies").and_then(|v| v.as_sequence()).unwrap();
    assert!(!proxies.is_empty());

    let first = proxies[0].as_mapping().unwrap();
    assert!(first.contains_key("server"));
    assert!(first.contains_key("port"));
    assert!(
        first.contains_key("password") || first.contains_key("uuid"),
        "expected ss2022 or vless-like fields"
    );
}

#[tokio::test]
async fn subscription_format_mihomo_without_profile_falls_back_to_clash_yaml() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let token = setup_subscription_fixtures(&tmp, &app)
        .await
        .subscription_token;

    let res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/yaml; charset=utf-8"
    );
    let body = body_text(res).await;
    let yaml: YamlValue = serde_yaml::from_str(&body).unwrap();
    let proxies = yaml.get("proxies").and_then(|v| v.as_sequence()).unwrap();
    assert!(!proxies.is_empty());

    let provider_system_res = app
        .oneshot(req(
            "GET",
            &format!("/api/sub/{token}/mihomo/provider/system"),
        ))
        .await
        .unwrap();
    assert_eq!(provider_system_res.status(), StatusCode::OK);
    let provider_system_yaml: YamlValue =
        serde_yaml::from_str(&body_text(provider_system_res).await).unwrap();
    let provider_system_proxy_names = provider_system_yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .unwrap()
        .iter()
        .filter_map(|proxy| proxy.get("name").and_then(YamlValue::as_str))
        .collect::<Vec<_>>();
    assert!(
        provider_system_proxy_names
            .iter()
            .any(|name| name.ends_with("-ss-chain")),
        "provider system payload should preserve chain proxies even without a saved Mihomo profile"
    );
}

#[tokio::test]
async fn subscription_format_mihomo_does_not_require_a_raft_leader() {
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let leader_app = build_app_with_cluster_store_and_raft(
        config.clone(),
        cluster.clone(),
        store.clone(),
        leader_raft(store.clone(), &cluster),
        ReconcileHandle::noop(),
    );
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &leader_app).await;
    let put_res = leader_app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!(
                "/api/admin/users/{}/subscription-mihomo-profile",
                fixtures.user_id
            ),
            json!({
                "mixin_yaml": "port: 0\nrules: []\n",
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);
    let follower_raft = no_leader_raft(store.clone(), &cluster);
    let follower_app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store,
        follower_raft,
        ReconcileHandle::noop(),
    );
    let res = follower_app
        .oneshot(req(
            "GET",
            &format!("/api/sub/{}?format=mihomo", fixtures.subscription_token),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/yaml; charset=utf-8"
    );
    let yaml: YamlValue = serde_yaml::from_str(&body_text(res).await).unwrap();
    let system_provider_url = yaml
        .get("proxy-providers")
        .and_then(YamlValue::as_mapping)
        .and_then(|providers| {
            providers.get(YamlValue::String(
                crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
            ))
        })
        .and_then(YamlValue::as_mapping)
        .and_then(|provider| provider.get(YamlValue::String("url".to_string())))
        .and_then(YamlValue::as_str)
        .unwrap();
    assert_eq!(
        system_provider_url,
        format!(
            "https://127.0.0.1:62416/api/sub/{}/mihomo/provider/system",
            fixtures.subscription_token
        )
    );
}

#[tokio::test]
async fn mihomo_subscription_paths_are_provider_only() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();

    let vless_res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": fixtures.node_id.clone(),
              "kind": "vless_reality_vision_tcp",
              "port": 8443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(vless_res.status(), StatusCode::OK);
    let vless_endpoint_id = body_json(vless_res).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_string();
    let access_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [
                { "endpoint_id": fixtures.endpoint_id.clone() },
                { "endpoint_id": vless_endpoint_id }
              ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(access_res.status(), StatusCode::OK);
    let token = fixtures.subscription_token.clone();

    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
                "mixin_yaml": "port: 0\nrules: []\n",
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let provider_res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(provider_res.status(), StatusCode::OK);
    let provider_yaml: YamlValue = serde_yaml::from_str(&body_text(provider_res).await).unwrap();
    let provider_map = provider_yaml
        .get("proxy-providers")
        .and_then(YamlValue::as_mapping)
        .expect("provider route should expose proxy-providers");
    let system_provider = provider_map
        .get(YamlValue::String(
            crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
        ))
        .and_then(YamlValue::as_mapping)
        .expect("provider route should inject xp-system-generated");
    let expected_system_provider_url =
        format!("https://127.0.0.1:62416/api/sub/{token}/mihomo/provider/system");
    assert_eq!(
        system_provider
            .get(YamlValue::String("url".to_string()))
            .and_then(YamlValue::as_str),
        Some(expected_system_provider_url.as_str())
    );
    let provider_proxy_names = provider_yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .unwrap()
        .iter()
        .filter_map(|proxy| proxy.get("name").and_then(YamlValue::as_str))
        .collect::<Vec<_>>();
    assert!(
        provider_proxy_names
            .iter()
            .all(|name| !name.ends_with("-ss")
                && !name.ends_with("-ss-chain")
                && !name.ends_with("-reality")
                && !name.ends_with("-reality-chain")),
        "provider main config should move generated system proxies into provider payload"
    );

    let explicit_legacy_res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{token}/mihomo/legacy")))
        .await
        .unwrap();
    assert_eq!(explicit_legacy_res.status(), StatusCode::NOT_FOUND);

    let provider_system_res = app
        .oneshot(req(
            "GET",
            &format!("/api/sub/{token}/mihomo/provider/system"),
        ))
        .await
        .unwrap();
    assert_eq!(provider_system_res.status(), StatusCode::OK);
    let provider_system_yaml: YamlValue =
        serde_yaml::from_str(&body_text(provider_system_res).await).unwrap();
    let provider_system_proxy_names = provider_system_yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .unwrap()
        .iter()
        .filter_map(|proxy| proxy.get("name").and_then(YamlValue::as_str))
        .collect::<Vec<_>>();
    assert!(
        provider_system_proxy_names
            .iter()
            .any(|name| name.ends_with("-ss")),
        "provider payload should expose system direct proxies"
    );
    assert!(
        provider_system_proxy_names
            .iter()
            .any(|name| name.ends_with("-reality")),
        "provider payload should expose reality direct proxies"
    );
}

#[tokio::test]
async fn mihomo_subscription_groups_new_probe_classified_nodes_without_template_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;

    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!(
                "/api/admin/users/{}/subscription-mihomo-profile",
                fixtures.user_id
            ),
            json!({
                "mixin_yaml": "port: 0\nrules: []\n",
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let extra_node = Node {
        node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
        node_name: xp_test_fixtures::label_nodebeta().to_owned(),
        access_host: xp_test_fixtures::host_fixture582().to_owned(),
        api_base_url: xp_test_fixtures::service_fixture583().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    {
        let mut store = store.lock().await;
        store.upsert_node(extra_node.clone()).unwrap();
        store.state_mut().node_egress_probes.insert(
            extra_node.node_id.clone(),
            sample_node_egress_probe(NodeSubscriptionRegion::Taiwan),
        );
    }

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": extra_node.node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 9393
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{}/access", fixtures.user_id),
            json!({
              "items": [{ "endpoint_id": endpoint_id }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(req(
            "GET",
            &format!("/api/sub/{}?format=mihomo", fixtures.subscription_token),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let _yaml: YamlValue = serde_yaml::from_str(&body_text(res).await).unwrap();
    let provider_system_res = app
        .oneshot(req(
            "GET",
            &format!(
                "/api/sub/{}/mihomo/provider/system",
                fixtures.subscription_token
            ),
        ))
        .await
        .unwrap();
    assert_eq!(provider_system_res.status(), StatusCode::OK);
    let provider_system_yaml: YamlValue =
        serde_yaml::from_str(&body_text(provider_system_res).await).unwrap();
    let proxy_names = provider_system_yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .unwrap()
        .iter()
        .filter_map(|proxy| proxy.get("name").and_then(YamlValue::as_str))
        .collect::<Vec<_>>();
    assert!(proxy_names.contains(&"nodebeta-ss"));
}

#[tokio::test]
async fn mihomo_provider_route_uses_forwarded_origin_for_system_provider_url() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token.clone();

    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
                "mixin_yaml": "port: 0\nrules: []\n",
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/sub/{token}/mihomo/provider"))
        .header(header::FORWARDED, "proto=https;host=sub.example.com")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let yaml: YamlValue = serde_yaml::from_str(&body_text(res).await).unwrap();
    let system_provider_url = yaml
        .get("proxy-providers")
        .and_then(YamlValue::as_mapping)
        .and_then(|providers| {
            providers.get(YamlValue::String(
                crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
            ))
        })
        .and_then(YamlValue::as_mapping)
        .and_then(|provider| provider.get(YamlValue::String("url".to_string())))
        .and_then(YamlValue::as_str)
        .unwrap();
    assert_eq!(
        system_provider_url,
        format!("https://sub.example.com/api/sub/{token}/mihomo/provider/system")
    );
}

#[tokio::test]
async fn mihomo_provider_route_rejects_reserved_system_provider_name_in_extra_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();

    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
                "mixin_yaml": "port: 0\nrules: []\n",
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": r#"xp-system-generated:
  type: http
  url: https://example.com/conflict
  path: ./conflict.yaml
"#,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(put_res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("xp-system-generated"),
        "reserved provider name conflict should be surfaced clearly"
    );
}

#[tokio::test]
async fn mihomo_mirror_query_rewrites_urls_and_rejects_non_mihomo_formats() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token.clone();
    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
                "mixin_yaml": r#"rule-providers:
  ads:
    type: http
    behavior: domain
    url: https://rules.example/ads.yaml
"#,
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let mirror_res = app
        .clone()
        .oneshot(req(
            "GET",
            &format!("/api/sub/{token}?format=mihomo&external_resources=mirror"),
        ))
        .await
        .unwrap();
    assert_eq!(mirror_res.status(), StatusCode::OK);
    let mirror_yaml: YamlValue = serde_yaml::from_str(&body_text(mirror_res).await).unwrap();
    let rule_url = mirror_yaml
        .get("rule-providers")
        .and_then(YamlValue::as_mapping)
        .and_then(|rules| rules.get("ads"))
        .and_then(YamlValue::as_mapping)
        .and_then(|provider| provider.get("url"))
        .and_then(YamlValue::as_str)
        .expect("mirror rule provider URL");
    assert!(rule_url.starts_with("https://127.0.0.1:62416/api/mihomo/resources/"));
    assert_eq!(
        mirror_yaml
            .get("rule-providers")
            .and_then(YamlValue::as_mapping)
            .and_then(|rules| rules.get("ads"))
            .and_then(YamlValue::as_mapping)
            .and_then(|provider| provider.get("proxy"))
            .and_then(YamlValue::as_str),
        Some("DIRECT")
    );

    store
        .lock()
        .await
        .state_mut()
        .user_mihomo_profiles
        .remove(&user_id);
    let mirror_without_profile = app
        .clone()
        .oneshot(req(
            "GET",
            &format!("/api/sub/{token}?format=mihomo&external_resources=mirror"),
        ))
        .await
        .unwrap();
    assert_eq!(
        mirror_without_profile.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let error = body_json(mirror_without_profile).await;
    assert_eq!(error["error"]["code"], "invalid_request");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("requires a Mihomo profile"))
    );
    let arbitrary_res = app.clone()
        .oneshot(req(
            "GET",
            "/api/mihomo/resources/0000000000000000000000000000000000000000000000000000000000000000?url=https%3A%2F%2Fexample.com%2Fanything",
        ))
        .await
        .unwrap();
    assert_eq!(arbitrary_res.status(), StatusCode::NOT_FOUND);
    assert_eq!(arbitrary_res.headers()[header::CACHE_CONTROL], "no-store");
    let method_path = format!("/api/mihomo/resources/{}", "0".repeat(64));
    let method_res = app
        .clone()
        .oneshot(req("POST", &method_path))
        .await
        .unwrap();
    assert_eq!(method_res.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(method_res.headers()[header::CACHE_CONTROL], "no-store");
    let raw_res = app
        .oneshot(req(
            "GET",
            &format!("/api/sub/{token}?format=raw&external_resources=mirror"),
        ))
        .await
        .unwrap();
    assert_eq!(raw_res.status(), StatusCode::BAD_REQUEST);
}
#[tokio::test]
async fn admin_user_mihomo_profile_roundtrip_and_subscription_rendering() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token.clone();
    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": r#"port: 0
proxy-groups:
  - name: "🛣️ JP/HK/TW"
    type: url-test
    use: []
rules: []
"#,
              "extra_proxies_yaml": r#"- name: "custom-direct"
  type: ss
  server: custom.example.com
  port: 443
  cipher: 2022-blake3-aes-128-gcm
  password: "abc:def"
  udp: true
- name: "custom-JP"
  type: ss
  server: japan.example.com
  port: 443
  cipher: 2022-blake3-aes-128-gcm
  password: "jp:def"
  udp: true
"#,
              "extra_proxy_providers_yaml": r#"providerA:
  type: http
  path: ./provider-a.yaml
  url: https://example.com/sub-a
"#,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let get_res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
        ))
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    let profile = body_json(get_res).await;
    assert_eq!(
        profile["mixin_yaml"].as_str().unwrap().contains("port: 0"),
        true
    );
    assert_eq!(
        profile["extra_proxy_providers_yaml"]
            .as_str()
            .unwrap()
            .contains("providerA"),
        true
    );
    assert!(
        profile.get("template_yaml").is_none(),
        "response should only expose mixin_yaml"
    );

    let sub_res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(sub_res.status(), StatusCode::OK);
    let sub_text = body_text(sub_res).await;
    let yaml: YamlValue = serde_yaml::from_str(&sub_text).unwrap();

    let providers = yaml
        .get("proxy-providers")
        .and_then(YamlValue::as_mapping)
        .expect("proxy-providers must exist");
    assert!(providers.contains_key("providerA"));

    let groups = yaml
        .get("proxy-groups")
        .and_then(YamlValue::as_sequence)
        .expect("proxy-groups must exist");
    let relay_group = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🛣️ example-com"))
        .expect("relay group missing");
    assert_eq!(
        relay_group.get("proxies"),
        Some(&YamlValue::Sequence(vec![YamlValue::String(
            "REJECT".to_string()
        )])),
        "relay groups without another subscribed Reality node must fail closed"
    );
    assert_eq!(
        relay_group.get("empty-fallback"),
        Some(&YamlValue::String("REJECT".to_string()))
    );
    assert_eq!(
        relay_group.get("url").and_then(YamlValue::as_str),
        Some("https://www.gstatic.com/generate_204")
    );
    assert!(
        relay_group.get("use").is_none(),
        "closed relay groups must not expose external providers"
    );
    assert!(
        relay_group.get("filter").is_none(),
        "closed relay groups must not expose an external provider filter"
    );

    for expected in ["🌟 Japan", "🔒 Japan"] {
        assert!(
            groups
                .iter()
                .any(|g| g.get("name").and_then(YamlValue::as_str) == Some(expected)),
            "compat region group missing from output: {expected}"
        );
    }
    assert!(!groups.iter().any(|g| {
        g.get("name")
            .and_then(YamlValue::as_str)
            .is_some_and(|name| name == "🤯 Japan")
    }));

    let proxies = yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .expect("proxies must exist");
    assert!(
        proxies.iter().all(|item| {
            item.get("name")
                .and_then(YamlValue::as_str)
                .map(|n| {
                    !n.ends_with("-ss")
                        && !n.ends_with("-ss-chain")
                        && !n.ends_with("-reality")
                        && !n.ends_with("-reality-chain")
                })
                .unwrap_or(true)
        }),
        "provider main config should not inline generated system proxies"
    );

    let system_provider = providers
        .get(YamlValue::String(
            crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
        ))
        .expect("provider route should include xp-system-generated");
    assert!(system_provider.is_mapping());

    let landing_group_name = "🛬 node-1";

    let landing_group = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some(landing_group_name))
        .expect("expected per-base landing group to exist");
    assert!(landing_group.get("proxies").is_none());
    let landing_use = landing_group
        .get("use")
        .and_then(YamlValue::as_sequence)
        .expect("landing group provider use missing")
        .iter()
        .filter_map(YamlValue::as_str)
        .collect::<Vec<_>>();
    assert!(landing_use.contains(&crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME));
    let landing_filter = landing_group
        .get("filter")
        .and_then(YamlValue::as_str)
        .expect("landing group chain filter missing");
    assert!(landing_filter.contains("node\\-1\\-ss\\-chain"));

    let japan_group = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🌟 Japan"))
        .expect("expected hidden Japan wrapper group");
    assert_eq!(
        japan_group.get("type"),
        Some(&YamlValue::String("fallback".to_string()))
    );
    assert_eq!(japan_group.get("hidden"), Some(&YamlValue::Bool(true)));
    let japan_group_proxies = japan_group
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .expect("Japan wrapper proxies missing")
        .iter()
        .filter_map(YamlValue::as_str)
        .collect::<Vec<_>>();
    assert_eq!(japan_group_proxies, vec!["🔒 Japan"]);

    let japan_alias = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🔒 Japan"))
        .expect("expected visible region group");
    let japan_use = japan_alias
        .get("use")
        .and_then(YamlValue::as_sequence)
        .expect("visible Japan group use missing")
        .iter()
        .filter_map(YamlValue::as_str)
        .collect::<Vec<_>>();
    assert_eq!(
        japan_use,
        vec![
            crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME,
            "providerA"
        ]
    );
    let japan_alias_proxies = japan_alias
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .map(|values| {
            values
                .iter()
                .filter_map(YamlValue::as_str)
                .collect::<Vec<_>>()
        });
    assert_eq!(japan_alias_proxies, None);

    let landing_pool = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🔒 落地"))
        .expect("expected built-in landing pool group 🔒 落地");
    assert_eq!(
        landing_pool.get("type"),
        Some(&YamlValue::String("url-test".to_string()))
    );
    if let Some(landing_pool_filter) = landing_pool.get("filter").and_then(YamlValue::as_str) {
        assert!(landing_pool_filter.contains("node\\-1\\-reality"));
        assert!(!landing_pool_filter.contains("node\\-1\\-ss"));

        if let Some(automatic_landing_pool) = groups
            .iter()
            .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🤯 落地"))
        {
            assert_eq!(
                automatic_landing_pool.get("type"),
                Some(&YamlValue::String("url-test".to_string()))
            );
            assert_eq!(
                automatic_landing_pool.get("hidden"),
                Some(&YamlValue::Bool(true))
            );
            let automatic_landing_filter = automatic_landing_pool
                .get("filter")
                .and_then(YamlValue::as_str)
                .expect("automatic landing filter missing");
            assert!(automatic_landing_filter.contains("node\\-1\\-reality"));
            assert!(!automatic_landing_filter.contains("node\\-1\\-ss"));
        }
    } else if let Some(landing_pool_proxies) =
        landing_pool.get("proxies").and_then(YamlValue::as_sequence)
    {
        let names = landing_pool_proxies
            .iter()
            .filter_map(YamlValue::as_str)
            .collect::<Vec<_>>();
        assert!(names.contains(&"🛬 node-1"));
        if let Some(automatic_landing_pool) = groups
            .iter()
            .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🤯 落地"))
        {
            assert_eq!(
                automatic_landing_pool.get("type"),
                Some(&YamlValue::String("url-test".to_string()))
            );
            assert_eq!(
                automatic_landing_pool.get("hidden"),
                Some(&YamlValue::Bool(true))
            );
            let automatic_landing_filter = automatic_landing_pool
                .get("filter")
                .and_then(YamlValue::as_str)
                .expect("automatic landing filter missing");
            assert!(automatic_landing_filter.contains("node\\-1\\-reality"));
            assert!(!automatic_landing_filter.contains("node\\-1\\-ss"));
        }
    } else {
        assert_eq!(
            landing_pool
                .get("proxies")
                .and_then(YamlValue::as_sequence)
                .expect("empty landing pool should retain DIRECT")
                .iter()
                .filter_map(YamlValue::as_str)
                .collect::<Vec<_>>(),
            vec!["DIRECT"]
        );
        assert!(
            !groups
                .iter()
                .any(|g| { g.get("name").and_then(YamlValue::as_str) == Some("🤯 落地") })
        );
    }
}

#[tokio::test]
async fn admin_user_mihomo_profile_rendering_without_proxy_providers_still_works() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token.clone();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": "port: 0
rules: []
",
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let sub_text = body_text(res).await;
    let yaml: YamlValue = serde_yaml::from_str(&sub_text).unwrap();

    let providers = yaml
        .get("proxy-providers")
        .and_then(YamlValue::as_mapping)
        .expect("proxy-providers must exist");
    assert!(
        providers.contains_key(YamlValue::String(
            crate::subscription::MIHOMO_SYSTEM_PROVIDER_NAME.to_string()
        )),
        "provider-only output should inject xp-system-generated even without user providers"
    );

    let groups = yaml
        .get("proxy-groups")
        .and_then(YamlValue::as_sequence)
        .expect("proxy-groups must exist");
    let relay_group = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🛣️ example-com"))
        .expect("relay group should still exist as a fail-closed group");
    let relay_proxies = relay_group
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .expect("relay group should contain the REJECT sentinel")
        .iter()
        .filter_map(YamlValue::as_str)
        .collect::<Vec<_>>();
    assert_eq!(relay_proxies, vec!["REJECT"]);
    assert!(relay_group.get("use").is_none());

    let provider_system_res = app
        .oneshot(req(
            "GET",
            &format!("/api/sub/{token}/mihomo/provider/system"),
        ))
        .await
        .unwrap();
    assert_eq!(provider_system_res.status(), StatusCode::OK);
    let provider_system_yaml: YamlValue =
        serde_yaml::from_str(&body_text(provider_system_res).await).unwrap();
    let provider_system_proxy_names = provider_system_yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .unwrap()
        .iter()
        .filter_map(|proxy| proxy.get("name").and_then(YamlValue::as_str))
        .collect::<Vec<_>>();
    assert!(
        provider_system_proxy_names
            .iter()
            .any(|name| name.ends_with("-ss")),
        "system payload should still include direct system proxies"
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_full_config_with_legacy_relay_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": r#"port: 0
proxies:
  - name: "custom-direct"
    type: ss
    server: custom.example.com
    port: 443
    cipher: 2022-blake3-aes-128-gcm
    password: "abc:def"
    udp: true
proxy-providers:
  providerA:
    type: http
    path: ./provider-a.yaml
    url: https://example.com/sub-a
proxy-groups:
  - name: "Auto"
    type: select
    use: ["providerA"]
    proxies: ["DIRECT", "🛣️ Japan", "🔒 Japan"]
  - name: "🛣️ Japan"
    type: url-test
    use: ["providerA"]
  - name: "🔒 Japan"
    type: fallback
    proxies: ["🛣️ Japan"]
rules: []
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("providerA") || message.contains("🛣️ Japan"),
        "full config with embedded providers/legacy relay aliases should fail final-config validation, got: {message}"
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_get_returns_raw_stored_full_config_and_render_preserves_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token;

    {
        let mut store = store.lock().await;
        store.state_mut().user_mihomo_profiles.insert(
            user_id.clone(),
            crate::state::UserMihomoProfile {
                mixin_yaml: r#"port: 0
proxies:
  - name: "custom-direct"
    type: ss
    server: custom.example.com
    port: 443
    cipher: 2022-blake3-aes-128-gcm
    password: "abc:def"
    udp: true
proxy-providers:
  providerA:
    type: http
    path: ./provider-a.yaml
    url: https://example.com/sub-a
proxy-groups:
  - name: "Auto"
    type: select
    use: ["providerA"]
    proxies: ["DIRECT"]
rules: []
"#
                .to_string(),
                extra_proxies_yaml: "".to_string(),
                extra_proxy_providers_yaml: "".to_string(),
            },
        );
        store.save().unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let profile = body_json(res).await;
    assert_eq!(
        profile["mixin_yaml"],
        r#"port: 0
proxies:
  - name: "custom-direct"
    type: ss
    server: custom.example.com
    port: 443
    cipher: 2022-blake3-aes-128-gcm
    password: "abc:def"
    udp: true
proxy-providers:
  providerA:
    type: http
    path: ./provider-a.yaml
    url: https://example.com/sub-a
proxy-groups:
  - name: "Auto"
    type: select
    use: ["providerA"]
    proxies: ["DIRECT"]
rules: []
"#
    );
    assert_eq!(profile["extra_proxies_yaml"], "");
    assert_eq!(profile["extra_proxy_providers_yaml"], "");

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let yaml: YamlValue = serde_yaml::from_str(&body_text(res).await).unwrap();
    let custom_direct = yaml
        .get("proxies")
        .and_then(YamlValue::as_sequence)
        .and_then(|proxies| {
            proxies.iter().find(|proxy| {
                proxy.get("name").and_then(YamlValue::as_str) == Some("custom-direct")
            })
        })
        .expect("custom-direct should render from stored mixin");
    assert_eq!(
        custom_direct.get("server").and_then(YamlValue::as_str),
        Some("custom.example.com")
    );
    let provider_a = yaml
        .get("proxy-providers")
        .and_then(YamlValue::as_mapping)
        .and_then(|map| map.get(YamlValue::String("providerA".to_string())))
        .and_then(YamlValue::as_mapping)
        .expect("providerA should render from stored mixin");
    assert_eq!(
        provider_a
            .get(YamlValue::String("path".to_string()))
            .and_then(YamlValue::as_str),
        Some("./provider-a.yaml")
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_get_returns_raw_conflicting_legacy_provider_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();

    {
        let mut store = store.lock().await;
        store.state_mut().user_mihomo_profiles.insert(
            user_id.clone(),
            crate::state::UserMihomoProfile {
                mixin_yaml: r#"port: 0
proxy-providers:
  providerA:
    type: http
    path: ./provider-a-from-mixin.yaml
    url: https://example.com/sub-a-from-mixin
rules: []
"#
                .to_string(),
                extra_proxies_yaml: "".to_string(),
                extra_proxy_providers_yaml: r#"providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
"#
                .to_string(),
            },
        );
        store.save().unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let profile = body_json(res).await;
    assert_eq!(
        profile["mixin_yaml"],
        r#"port: 0
proxy-providers:
  providerA:
    type: http
    path: ./provider-a-from-mixin.yaml
    url: https://example.com/sub-a-from-mixin
rules: []
"#
    );
    assert_eq!(
        profile["extra_proxy_providers_yaml"],
        r#"providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
"#
    );
}

#[tokio::test]
async fn subscription_format_mihomo_renders_conflicting_legacy_provider_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token;

    {
        let mut store = store.lock().await;
        store.state_mut().user_mihomo_profiles.insert(
            user_id,
            crate::state::UserMihomoProfile {
                mixin_yaml: r#"port: 0
proxy-providers:
  providerA:
    type: http
    path: ./provider-a-from-mixin.yaml
    url: https://example.com/sub-a-from-mixin
proxy-groups:
  - name: Auto
    type: select
    use: [providerA]
rules: []
"#
                .to_string(),
                extra_proxies_yaml: "".to_string(),
                extra_proxy_providers_yaml: r#"providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
"#
                .to_string(),
            },
        );
        store.save().unwrap();
    }

    let res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("providerA"),
        "conflicting provider definitions should fail validation, got: {message}"
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_get_returns_raw_invalid_stored_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();

    {
        let mut store = store.lock().await;
        store.state_mut().user_mihomo_profiles.insert(
            user_id.clone(),
            crate::state::UserMihomoProfile {
                mixin_yaml: "port: [
"
                .to_string(),
                extra_proxies_yaml: "".to_string(),
                extra_proxy_providers_yaml: "".to_string(),
            },
        );
        store.save().unwrap();
    }

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let profile = body_json(res).await;
    assert_eq!(
        profile["mixin_yaml"],
        "port: [
"
    );
    assert_eq!(profile["extra_proxies_yaml"], "");
    assert_eq!(profile["extra_proxy_providers_yaml"], "");
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_legacy_template_yaml_field() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "template_yaml": "port: 0
rules: []
",
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn subscription_format_mihomo_renders_without_proxy_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": r#"port: 0
proxy-groups:
  - name: "Auto"
    type: select
    proxies: ["🛣️ JP/HK/TW"]
rules: []
"#,
              "extra_proxies_yaml": r#"- name: "custom-direct"
  type: ss
  server: custom.example.com
  port: 443
  cipher: 2022-blake3-aes-128-gcm
  password: "abc:def"
  udp: true
"#,
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("🛣️ JP/HK/TW"),
        "legacy shared relay alias should be rejected, got: {message}"
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_undefined_final_proxy_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;

    let cases = vec![
        (
            json!({
              "mixin_yaml": r#"port: 0
proxy-groups:
  - name: "Auto"
    type: select
    proxies: ["MissingGroup"]
rules: []
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
            ".proxies[0]: MissingGroup",
        ),
        (
            json!({
              "mixin_yaml": r#"port: 0
proxy-groups:
  - name: "Auto"
    type: select
    use: ["providerA"]
rules: []
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
            ".use[0]: providerA",
        ),
        (
            json!({
              "mixin_yaml": "port: 0\nrules: []\n",
              "extra_proxies_yaml": r#"- name: "custom-direct"
  type: ss
  server: custom.example.com
  port: 443
  cipher: 2022-blake3-aes-128-gcm
  password: "abc:def"
  udp: true
  dialer-proxy: MissingDialer
"#,
              "extra_proxy_providers_yaml": "",
            }),
            ".dialer-proxy: MissingDialer",
        ),
        (
            json!({
              "mixin_yaml": r#"port: 0
rules:
  - MATCH,MissingTarget
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
            "rules[0]: MissingTarget",
        ),
    ];

    for (payload, expected_site) in cases {
        let res = app
            .clone()
            .oneshot(req_authed_json(
                "PUT",
                &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
                payload,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_json(res).await;
        assert_eq!(body["error"]["code"], "invalid_request");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(expected_site),
            "expected validation site in message: {expected_site}, got: {message}"
        );
    }
}

#[tokio::test]
async fn mihomo_subscription_replays_helper_template_order_for_user_groups() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;
    let token = fixtures.subscription_token.clone();
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": r#"proxy-group:
  proxies:
    - 🌟 Japan
    - 🌟 Korea
    - 🌟 Singapore
    - 🌟 HongKong
    - 🌟 Taiwan
    - 🌟 US
    - 💎 高质量
app-proxy-group:
  proxies:
    - 🚀 节点选择
    - 💎 高质量
    - 🗽 大流量
    - 🌟 Japan
    - 🌟 Korea
    - 🌟 Singapore
    - 🌟 HongKong
    - 🌟 Taiwan
    - 🌟 US
    - 🎯 全球直连
    - 🛑 全球拦截
port: 0
proxy-groups:
  - name: "🌟 Singapore"
    type: select
    hidden: true
    proxies: ["DIRECT"]
  - name: "🌟 US"
    type: select
    hidden: true
    proxies: ["DIRECT"]
  - name: "💎 高质量"
    type: select
    proxies: ["DIRECT"]
  - name: "🗽 大流量"
    type: select
    proxies: ["DIRECT"]
  - name: "🎯 全球直连"
    type: select
    proxies: ["DIRECT"]
  - name: "🛑 全球拦截"
    type: select
    proxies: ["REJECT"]
  - name: "Custom Select"
    type: select
    proxies:
      - 💎 高质量
      - 🌟 US
      - 🌟 Japan
      - 🌟 Singapore
  - name: "🐟 漏网之鱼"
    type: select
    proxies:
      - 🛑 全球拦截
      - 🗽 大流量
      - 🌟 US
      - 🚀 节点选择
      - 🌟 Japan
      - 🎯 全球直连
      - 💎 高质量
      - 🌟 Singapore
  - name: "🤖 AI"
    type: select
    proxies:
      - 🌟 US
      - 🎯 全球直连
      - 🌟 Japan
      - 🗽 大流量
      - 🚀 节点选择
      - 💎 高质量
      - 🌟 Singapore
  - name: "Hidden Auto"
    type: select
    hidden: true
    proxies:
      - 💎 高质量
      - 🌟 US
      - 🌟 Japan
      - 🌟 Singapore
rules: []
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let sub_text = body_text(res).await;
    let yaml: YamlValue = serde_yaml::from_str(&sub_text).unwrap();
    let groups = yaml
        .get("proxy-groups")
        .and_then(YamlValue::as_sequence)
        .expect("proxy-groups must exist");

    let group_refs = |name: &str| {
        groups
            .iter()
            .find(|group| group.get("name").and_then(YamlValue::as_str) == Some(name))
            .and_then(|group| group.get("proxies"))
            .and_then(YamlValue::as_sequence)
            .expect("proxy refs must exist")
            .iter()
            .filter_map(YamlValue::as_str)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        group_refs("🚀 节点选择"),
        vec![
            "🌟 Japan",
            "🌟 HongKong",
            "🌟 Taiwan",
            "🌟 Korea",
            "🌟 Singapore",
            "🌟 US",
            "🌟 Other",
            "🛬 node-1",
            "💎 高质量",
        ]
    );
    assert_eq!(
        group_refs("Custom Select"),
        vec!["🌟 Japan", "🌟 Singapore", "🌟 US", "💎 高质量",]
    );
    assert_eq!(
        group_refs("🐟 漏网之鱼"),
        vec![
            "🚀 节点选择",
            "💎 高质量",
            "🗽 大流量",
            "🌟 Japan",
            "🌟 Singapore",
            "🌟 US",
            "🎯 全球直连",
            "🛑 全球拦截",
        ]
    );
    assert_eq!(
        group_refs("🤖 AI"),
        vec![
            "🚀 节点选择",
            "💎 高质量",
            "🗽 大流量",
            "🌟 Japan",
            "🌟 Singapore",
            "🌟 US",
            "🎯 全球直连",
        ]
    );
    assert_eq!(
        group_refs("Hidden Auto"),
        vec!["🌟 Japan", "🌟 Singapore", "🌟 US", "💎 高质量"]
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_legacy_landing_refs_before_helper_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": r#"proxy-group_with_relay:
  proxies:
    - 🌟 Japan
    - 🌟 Korea
    - 🌟 Singapore
    - 🌟 HongKong
    - 🌟 Taiwan
    - 🌟 US
    - 🛬 Legacy-A
    - 💎 高质量
    - Legacy-A-ss
port: 0
proxy-groups:
  - name: "🌟 Singapore"
    type: select
    hidden: true
    proxies: ["DIRECT"]
  - name: "🌟 US"
    type: select
    hidden: true
    proxies: ["DIRECT"]
  - name: "💎 高质量"
    type: select
    proxies: ["DIRECT"]
  - name: "Custom Select"
    type: select
    proxies:
      - Legacy-A-ss
      - 💎 高质量
      - 🛣️ JP/HK/TW
      - 🌟 Singapore
      - 🌟 US
      - 🛬 Legacy-A
rules: []
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("🛬 Legacy-A") && message.contains(".proxies["),
        "legacy relay references should fail generic final-config validation, got: {message}"
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_landing_only_legacy_refs_before_helper_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
              "mixin_yaml": r#"proxy-group_with_relay:
  proxies:
    - 🌟 Japan
    - 🌟 Korea
    - 🌟 Singapore
    - 🌟 HongKong
    - 🌟 Taiwan
    - 🌟 US
    - 🛬 Legacy-A
    - 💎 高质量
port: 0
proxy-groups:
  - name: "🌟 Singapore"
    type: select
    hidden: true
    proxies: ["DIRECT"]
  - name: "🌟 US"
    type: select
    hidden: true
    proxies: ["DIRECT"]
  - name: "💎 高质量"
    type: select
    proxies: ["DIRECT"]
  - name: "Custom Select"
    type: select
    proxies:
      - 💎 高质量
      - 🛣️ JP/HK/TW
      - 🌟 Singapore
      - 🌟 US
      - 🛬 Legacy-A
rules: []
"#,
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("🛬 Legacy-A") && message.contains(".proxies["),
        "legacy relay references should fail generic final-config validation, got: {message}"
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_invalid_yaml_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;
    let cases = vec![
        (
            json!({
              "mixin_yaml": "- not-a-mapping
            ",
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "",
            }),
            "mixin_yaml must be a yaml mapping",
        ),
        (
            json!({
              "mixin_yaml": "port: 0
            ",
              "extra_proxies_yaml": "k: v
            ",
              "extra_proxy_providers_yaml": "",
            }),
            "extra_proxies_yaml must be a yaml sequence or empty string",
        ),
        (
            json!({
              "mixin_yaml": "port: 0
            ",
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "- not-a-mapping
            ",
            }),
            "extra_proxy_providers_yaml must be a yaml mapping or empty string",
        ),
        (
            json!({
              "mixin_yaml": "port: 0
proxies:
  - name: x
    type: ss
    server: example.com
    port: 443
    cipher: 2022-blake3-aes-128-gcm
    password: abc:def
    udp: true
",
              "extra_proxies_yaml": "- name: y
  type: ss
  server: example.org
  port: 443
  cipher: 2022-blake3-aes-128-gcm
  password: ghi:jkl
  udp: true
",
              "extra_proxy_providers_yaml": "",
            }),
            "mixin_yaml.proxies cannot be combined with extra_proxies_yaml",
        ),
        (
            json!({
              "mixin_yaml": "port: 0
proxy-providers:
  providerA:
    type: http
    path: ./provider-a.yaml
    url: https://example.com/sub-a
",
              "extra_proxies_yaml": "",
              "extra_proxy_providers_yaml": "providerB:
  type: http
  path: ./provider-b.yaml
  url: https://example.com/sub-b
",
            }),
            "mixin_yaml.proxy-providers cannot be combined with extra_proxy_providers_yaml",
        ),
    ];

    for (payload, expected_message) in cases {
        let res = app
            .clone()
            .oneshot(req_authed_json(
                "PUT",
                &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
                payload,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_json(res).await;
        assert_eq!(body["error"]["code"], "invalid_request");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(expected_message)),
            "expected message to contain: {expected_message}"
        );
    }
}

#[tokio::test]
async fn subscription_token_reset_invalidates_old_token() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let old_token = fixtures.subscription_token;
    let user_id = fixtures.user_id;

    let res = app
        .clone()
        .oneshot(req_authed(
            "POST",
            &format!("/api/admin/users/{user_id}/reset-token"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    let new_token = json["subscription_token"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req("GET", &format!("/api/sub/{old_token}?format=raw")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{new_token}?format=raw")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn subscription_removed_access_not_in_output() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let token = fixtures.subscription_token;
    let user_id = fixtures.user_id;
    let password = fixtures.ss2022_password;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": []
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=raw")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let raw_body = body_text(res).await;
    assert!(!raw_body.contains(&password));
}

#[tokio::test]
async fn put_user_access_empty_removes_usage_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let membership_key = fixtures.membership_key.clone();
    let user_id = fixtures.user_id.clone();
    let banned_at = "2025-12-18T00:00:00Z".to_string();

    {
        let mut store = store.lock().await;
        store.set_quota_banned(&membership_key, banned_at).unwrap();
        assert!(
            store
                .get_membership_usage(&membership_key)
                .unwrap()
                .quota_banned
        );
    }
    record_inbound_ip_usage_samples(
        &store,
        crate::inbound_ip_usage::floor_minute(chrono::Utc::now()),
        false,
        vec![crate::inbound_ip_usage::InboundIpMinuteSample {
            membership_key: membership_key.clone(),
            user_id: user_id.clone(),
            node_id: fixtures.node_id.clone(),
            endpoint_id: fixtures.endpoint_id.clone(),
            endpoint_tag: fixtures.endpoint_tag.clone(),
            ips: vec!["203.0.113.7".to_string()],
        }],
    )
    .await;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({ "items": [] }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let store = store.lock().await;
    assert!(store.get_membership_usage(&membership_key).is_none());
    assert!(
        !store
            .inbound_ip_usage()
            .memberships
            .contains_key(&membership_key)
    );
}

#[tokio::test]
async fn admin_alerts_local_reports_quota_banned_membership() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let user = body_json(res).await;
    let user_id = user["user_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({
              "items": [{
                "endpoint_id": endpoint_id
              }]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    drop(res);
    let membership_key = membership_key(&user_id, &endpoint_id);

    let banned_at = "2025-12-18T00:00:00Z".to_string();
    {
        let mut store = store.lock().await;
        store
            .set_quota_banned(&membership_key, banned_at.clone())
            .unwrap();
    }

    let res = app
        .oneshot(req_authed("GET", "/api/admin/alerts?scope=local"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["partial"], false);
    assert_eq!(json["unreachable_nodes"], json!([]));

    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["type"], "quota_banned_membership");
    assert_eq!(item["membership_key"], membership_key);
    assert_eq!(item["user_id"], user_id);
    assert_eq!(item["endpoint_id"], endpoint_id);
    assert_eq!(item["owner_node_id"], node_id);
    assert_eq!(item["quota_banned"], true);
    assert_eq!(item["quota_banned_at"], banned_at);
    assert_eq!(
        item["message"],
        "quota enforced on owner node (membership is blocked)"
    );
    assert_eq!(
        item["action_hint"],
        "wait for rollover/unban or adjust quota policy"
    );
}

#[tokio::test]
async fn admin_alerts_reports_partial_when_node_unreachable() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let remote_node_id = xp_test_fixtures::identifier_ulid_c().to_owned();
    {
        let mut store = store.lock().await;
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_c().to_owned(),
                node_name: xp_test_fixtures::label_node_unreachable().to_owned(),
                access_host: xp_test_fixtures::label_empty().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback1().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .unwrap();
    }

    let res = app
        .oneshot(req_authed("GET", "/api/admin/alerts"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["partial"], true);
    assert_eq!(json["unreachable_nodes"], json!([remote_node_id]));
}

#[tokio::test]
async fn node_ip_usage_returns_series_timeline_and_ip_list() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let (
        node_id,
        membership_one,
        membership_two,
        endpoint_one_tag,
        endpoint_two_tag,
        minute0,
        minute1,
    ) = {
        let mut store = store.lock().await;
        let node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let user = store.create_user("alice".to_string(), None).unwrap();
        let endpoint_one = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        let endpoint_two = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8389,
                json!({}),
            )
            .unwrap();
        crate::state::DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![
                endpoint_one.endpoint_id.clone(),
                endpoint_two.endpoint_id.clone(),
            ],
        }
        .apply(store.state_mut())
        .unwrap();

        let minute0 = crate::inbound_ip_usage::floor_minute(chrono::Utc::now())
            - chrono::Duration::minutes(1);
        let minute1 = minute0 + chrono::Duration::minutes(1);
        let resolver = TestGeoLookup;
        let membership_one = membership_key(&user.user_id, &endpoint_one.endpoint_id);
        let membership_two = membership_key(&user.user_id, &endpoint_two.endpoint_id);
        store
            .record_inbound_ip_usage_samples(
                minute0,
                false,
                &[crate::inbound_ip_usage::InboundIpMinuteSample {
                    membership_key: membership_one.clone(),
                    user_id: user.user_id.clone(),
                    node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                    endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
                    endpoint_tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
                    ips: vec!["203.0.113.7".to_string()],
                }],
                &resolver,
                true,
            )
            .unwrap();
        store
            .record_inbound_ip_usage_samples(
                minute1,
                false,
                &[
                    crate::inbound_ip_usage::InboundIpMinuteSample {
                        membership_key: membership_one.clone(),
                        user_id: user.user_id.clone(),
                        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                        endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
                        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
                        ips: vec!["203.0.113.7".to_string()],
                    },
                    crate::inbound_ip_usage::InboundIpMinuteSample {
                        membership_key: membership_two.clone(),
                        user_id: user.user_id.clone(),
                        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                        endpoint_id: xp_test_fixtures::endpoint_id_fixture586().to_owned(),
                        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture587().to_owned(),
                        ips: vec!["203.0.113.7".to_string(), "198.51.100.9".to_string()],
                    },
                ],
                &resolver,
                true,
            )
            .unwrap();

        (
            node_id,
            membership_one,
            membership_two,
            endpoint_one.tag,
            endpoint_two.tag,
            minute0.to_rfc3339(),
            minute1.to_rfc3339(),
        )
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/ip-usage?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    assert_eq!(json["node"]["node_id"], node_id);
    assert_eq!(json["window"], "24h");
    assert_eq!(json["window_end"], minute1);
    assert_eq!(json["unique_ip_series"].as_array().unwrap().len(), 24 * 60);
    assert_eq!(series_count_at(&json["unique_ip_series"], &minute0), 1);
    assert_eq!(series_count_at(&json["unique_ip_series"], &minute1), 2);
    assert_eq!(warning_codes(&json["warnings"]), Vec::<String>::new());

    let timeline = json["timeline"].as_array().unwrap();
    assert_eq!(timeline.len(), 3);
    let merged_lane = timeline
        .iter()
        .find(|item| item["endpoint_tag"] == endpoint_one_tag && item["ip"] == "203.0.113.7")
        .expect("merged lane");
    assert_eq!(merged_lane["minutes"], 2);
    assert_eq!(merged_lane["segments"].as_array().unwrap().len(), 1);
    assert_eq!(merged_lane["segments"][0]["start_minute"], minute0);
    assert_eq!(merged_lane["segments"][0]["end_minute"], minute1);

    let ip_entry = json["ips"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["ip"] == "203.0.113.7")
        .expect("ip entry");
    assert_eq!(ip_entry["minutes"], 2);
    let mut endpoint_tags = ip_entry["endpoint_tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    endpoint_tags.sort();
    let mut expected_tags = vec![endpoint_one_tag, endpoint_two_tag];
    expected_tags.sort();
    assert_eq!(endpoint_tags, expected_tags);
    assert_eq!(ip_entry["region"], "");
    assert_eq!(ip_entry["operator"], "");

    let store = store.lock().await;
    assert!(store.get_membership_usage(&membership_one).is_none());
    assert!(store.get_membership_usage(&membership_two).is_none());
}

#[tokio::test]
async fn user_ip_usage_groups_local_data_and_merges_warnings() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let (user_id, node_id, endpoint_tag, minute) = {
        let mut store = store.lock().await;
        let node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let user = store.create_user("alice".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        crate::state::DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![endpoint.endpoint_id.clone()],
        }
        .apply(store.state_mut())
        .unwrap();

        let membership = membership_key(&user.user_id, &endpoint.endpoint_id);
        let minute = crate::inbound_ip_usage::floor_minute(chrono::Utc::now());
        let resolver = TestGeoLookup;
        store
            .record_inbound_ip_usage_samples(
                minute,
                false,
                &[crate::inbound_ip_usage::InboundIpMinuteSample {
                    membership_key: membership,
                    user_id: user.user_id.clone(),
                    node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                    endpoint_id: xp_test_fixtures::endpoint_id_fixture533().to_owned(),
                    endpoint_tag: xp_test_fixtures::endpoint_tag_fixture535().to_owned(),
                    ips: vec!["203.0.113.9".to_string()],
                }],
                &resolver,
                true,
            )
            .unwrap();
        store
            .update_inbound_ip_usage(|usage| {
                usage.online_stats_unavailable = true;
            })
            .unwrap();

        (user.user_id, node_id, endpoint.tag, minute.to_rfc3339())
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/ip-usage?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    assert_eq!(json["user"]["user_id"], user_id);
    assert_eq!(json["window"], "24h");
    assert_eq!(json["partial"], false);
    assert_eq!(json["unreachable_nodes"], json!([]));
    assert_eq!(
        warning_codes(&json["warnings"]),
        vec!["online_stats_unavailable".to_string()]
    );

    let groups = json["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group["node"]["node_id"], node_id);
    assert_eq!(group["window_end"], minute);
    assert_eq!(
        warning_codes(&group["warnings"]),
        vec!["online_stats_unavailable".to_string()]
    );
    assert_eq!(series_count_at(&group["unique_ip_series"], &minute), 1);
    assert_eq!(
        group["timeline"].as_array().unwrap()[0]["endpoint_tag"],
        endpoint_tag
    );
    assert_eq!(group["ips"].as_array().unwrap()[0]["ip"], "203.0.113.9");
}

#[tokio::test]
async fn node_ip_usage_includes_geo_lookup_failed_warning_when_enabled_and_upstream_errors() {
    let tmp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let mut config = test_config(tmp.path().to_path_buf());
    config.ip_geo_enabled = true;
    config.ip_geo_origin = server.uri();

    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();

    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );

    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    geo_db_update
        .resolver()
        .prime_ips(["8.8.8.8".to_string()])
        .await
        .unwrap_err();

    let app = build_router(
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
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
    );

    let node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node")
    };

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/ip-usage?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["geo_source"], "country_is");
    assert_eq!(
        warning_codes(&json["warnings"]),
        vec!["ip_geo_lookup_failed".to_string()]
    );
}

#[test]
fn normalize_ip_usage_warnings_filters_legacy_geo_db_missing() {
    let warnings = vec![
        crate::inbound_ip_usage::InboundIpUsageWarning {
            code: "geo_db_missing".to_string(),
            message: "legacy".to_string(),
        },
        crate::inbound_ip_usage::InboundIpUsageWarning {
            code: "online_stats_unavailable".to_string(),
            message: "xray is missing".to_string(),
        },
    ];
    let out = super::normalize_ip_usage_warnings(warnings);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].code, "online_stats_unavailable");
}

#[tokio::test]
async fn user_ip_usage_marks_remote_nodes_as_partial() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let (user_id, local_node_id, remote_node_id) = {
        let mut store = store.lock().await;
        let local_node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let remote_node_id = xp_test_fixtures::identifier_ulid_c().to_owned();
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_c().to_owned(),
                node_name: xp_test_fixtures::label_node_remote().to_owned(),
                access_host: xp_test_fixtures::label_empty().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback1().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .unwrap();

        let user = store.create_user("alice".to_string(), None).unwrap();
        let local_endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        let remote_endpoint = store
            .create_endpoint(
                remote_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                9393,
                json!({}),
            )
            .unwrap();
        crate::state::DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![
                local_endpoint.endpoint_id.clone(),
                remote_endpoint.endpoint_id.clone(),
            ],
        }
        .apply(store.state_mut())
        .unwrap();

        let minute = crate::inbound_ip_usage::floor_minute(chrono::Utc::now());
        let resolver = TestGeoLookup;
        store
            .record_inbound_ip_usage_samples(
                minute,
                false,
                &[crate::inbound_ip_usage::InboundIpMinuteSample {
                    membership_key: membership_key(&user.user_id, &local_endpoint.endpoint_id),
                    user_id: user.user_id.clone(),
                    node_id: xp_test_fixtures::node_id_fixture588().to_owned(),
                    endpoint_id: xp_test_fixtures::endpoint_id_fixture589().to_owned(),
                    endpoint_tag: xp_test_fixtures::endpoint_tag_fixture590().to_owned(),
                    ips: vec!["203.0.113.20".to_string()],
                }],
                &resolver,
                true,
            )
            .unwrap();

        (user.user_id, local_node_id, remote_node_id)
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/ip-usage?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    assert_eq!(json["partial"], true);
    assert_eq!(json["unreachable_nodes"], json!([remote_node_id]));
    let groups = json["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["node"]["node_id"], local_node_id);
}

#[tokio::test]
async fn ip_usage_rejects_invalid_window_values() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let (node_id, user_id) = {
        let mut store = store.lock().await;
        let node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let user = store.create_user("alice".to_string(), None).unwrap();
        (node_id, user.user_id)
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/ip-usage?window=nope"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/ip-usage?window=nope"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn traffic_rejects_invalid_window_values() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let (node_id, user_id) = {
        let mut store = store.lock().await;
        let node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let user = store.create_user("alice".to_string(), None).unwrap();
        (node_id, user.user_id)
    };

    for uri in [
        format!("/api/admin/nodes/{node_id}/traffic?window=nope"),
        format!("/api/admin/users/{user_id}/traffic?window=nope"),
    ] {
        let res = app.clone().oneshot(req_authed("GET", &uri)).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let json = body_json(res).await;
        assert_eq!(json["error"]["code"], "invalid_request");
    }
}

#[tokio::test]
async fn user_traffic_returns_partial_report_when_all_membership_nodes_are_unreachable() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let (user_id, remote_node_id) = {
        let mut store = store.lock().await;
        let remote_node_id = xp_test_fixtures::identifier_ulid_c().to_owned();
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_c().to_owned(),
                node_name: xp_test_fixtures::label_node_unreachable().to_owned(),
                access_host: xp_test_fixtures::label_empty().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback1().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .unwrap();
        let user = store.create_user("alice".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                remote_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![endpoint.endpoint_id],
        }
        .apply(store.state_mut())
        .unwrap();
        (user.user_id, remote_node_id)
    };

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/traffic?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["partial"], true);
    assert_eq!(json["traffic"]["partial"], true);
    assert_eq!(json["unreachable_nodes"], json!([remote_node_id]));
    assert_eq!(json["traffic"]["current"].as_array().unwrap().len(), 288);
}
#[tokio::test]
async fn node_tcp_connections_returns_per_endpoint_series() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let (node_id, minute0, minute1, endpoint_one_id, endpoint_two_id, endpoint_one_tag) = {
        let mut store = store.lock().await;
        let node = Node {
            node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
            node_name: xp_test_fixtures::label_tcp_node().to_owned(),
            access_host: xp_test_fixtures::label_empty().to_owned(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            quota_limit_bytes: 0,
            quota_reset: NodeQuotaReset::default(),
        };
        DesiredStateCommand::UpsertNode {
            node: node.clone(),
            join_session: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let endpoint_one = crate::domain::Endpoint {
            endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
            node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
            tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8388,
            meta: json!({}),
        };
        let endpoint_two = crate::domain::Endpoint {
            endpoint_id: xp_test_fixtures::endpoint_id_fixture586().to_owned(),
            node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
            tag: xp_test_fixtures::endpoint_tag_fixture587().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8389,
            meta: json!({}),
        };
        DesiredStateCommand::UpsertEndpoint {
            endpoint: endpoint_one.clone(),
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        DesiredStateCommand::UpsertEndpoint {
            endpoint: endpoint_two.clone(),
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let minute0 = crate::tcp_connection_usage::floor_minute(chrono::Utc::now())
            - chrono::Duration::minutes(1);
        let minute1 = minute0 + chrono::Duration::minutes(1);
        store
            .record_tcp_connection_usage_samples(
                minute0,
                true,
                None,
                &[
                    crate::tcp_connection_usage::TcpConnectionMinuteSample {
                        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                        endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
                        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
                        port: endpoint_one.port,
                        count: 2,
                    },
                    crate::tcp_connection_usage::TcpConnectionMinuteSample {
                        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                        endpoint_id: xp_test_fixtures::endpoint_id_fixture586().to_owned(),
                        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture587().to_owned(),
                        port: endpoint_two.port,
                        count: 1,
                    },
                ],
            )
            .unwrap();
        store
            .record_tcp_connection_usage_samples(
                minute1,
                true,
                None,
                &[
                    crate::tcp_connection_usage::TcpConnectionMinuteSample {
                        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                        endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
                        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
                        port: endpoint_one.port,
                        count: 4,
                    },
                    crate::tcp_connection_usage::TcpConnectionMinuteSample {
                        node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                        endpoint_id: xp_test_fixtures::endpoint_id_fixture586().to_owned(),
                        endpoint_tag: xp_test_fixtures::endpoint_tag_fixture587().to_owned(),
                        port: endpoint_two.port,
                        count: 3,
                    },
                ],
            )
            .unwrap();

        (
            node.node_id,
            crate::tcp_connection_usage::floor_minute(minute0)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            crate::tcp_connection_usage::floor_minute(minute1)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            endpoint_one.endpoint_id,
            endpoint_two.endpoint_id,
            endpoint_one.tag,
        )
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;

    assert_eq!(json["node"]["node_id"], node_id);
    assert_eq!(json["window"], "24h");
    assert_eq!(json["window_end"], minute1);
    assert_eq!(warning_codes(&json["warnings"]), Vec::<String>::new());
    assert_eq!(json["endpoints"].as_array().unwrap().len(), 2);

    let endpoint_ids = json["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["endpoint_id"].as_str())
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert!(endpoint_ids.contains(&endpoint_one_id));
    assert!(endpoint_ids.contains(&endpoint_two_id));

    let endpoint_one_series = json["per_endpoint_series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["endpoint_id"] == endpoint_one_id)
        .expect("endpoint one series");
    assert_eq!(endpoint_one_series["endpoint_tag"], endpoint_one_tag);
    assert_eq!(series_count_at(&endpoint_one_series["series"], &minute0), 2);
    assert_eq!(series_count_at(&endpoint_one_series["series"], &minute1), 4);
}

#[tokio::test]
async fn node_tcp_connections_returns_unsupported_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let node_id = {
        let mut store = store.lock().await;
        let node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let endpoint = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        store
            .record_tcp_connection_usage_samples(
                crate::tcp_connection_usage::floor_minute(chrono::Utc::now()),
                false,
                Some(crate::tcp_connection_usage::TcpConnectionUsageWarning {
                    code: "socket_read_failed".to_string(),
                    message: "failed to read /proc/net/tcp".to_string(),
                }),
                &[crate::tcp_connection_usage::TcpConnectionMinuteSample {
                    node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                    endpoint_id: xp_test_fixtures::endpoint_id_fixture533().to_owned(),
                    endpoint_tag: xp_test_fixtures::endpoint_tag_fixture534().to_owned(),
                    port: endpoint.port,
                    count: 0,
                }],
            )
            .unwrap();
        node_id
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(
        warning_codes(&json["warnings"]),
        vec![
            "socket_read_failed".to_string(),
            "unsupported_platform".to_string()
        ]
    );
}

#[tokio::test]
async fn tcp_connections_reject_invalid_window_values() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node")
    };

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=nope"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn admin_delete_user_removes_usage_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let membership_key = fixtures.membership_key.clone();
    let user_id = fixtures.user_id.clone();

    {
        let mut store = store.lock().await;
        store
            .set_quota_banned(&membership_key, "2025-12-18T00:00:00Z".to_string())
            .unwrap();
        assert!(store.get_membership_usage(&membership_key).is_some());
    }
    record_inbound_ip_usage_samples(
        &store,
        crate::inbound_ip_usage::floor_minute(chrono::Utc::now()),
        false,
        vec![crate::inbound_ip_usage::InboundIpMinuteSample {
            membership_key: membership_key.clone(),
            user_id: user_id.clone(),
            node_id: fixtures.node_id.clone(),
            endpoint_id: fixtures.endpoint_id.clone(),
            endpoint_tag: fixtures.endpoint_tag.clone(),
            ips: vec!["203.0.113.7".to_string()],
        }],
    )
    .await;

    let res = app
        .oneshot(req_authed("DELETE", &format!("/api/admin/users/{user_id}")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let store = store.lock().await;
    assert!(store.get_membership_usage(&membership_key).is_none());
    assert!(
        !store
            .inbound_ip_usage()
            .memberships
            .contains_key(&membership_key)
    );
}

#[tokio::test]
async fn subscription_invalid_format_returns_400_invalid_request() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;

    let token = setup_subscription_fixtures(&tmp, &app)
        .await
        .subscription_token;

    let res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=wat")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn subscription_unknown_token_returns_404_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app.oneshot(req("GET", "/api/sub/sub_nope")).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");
}

#[tokio::test]
async fn persistence_smoke_user_roundtrip_via_api() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();

    let config = test_config(data_dir.clone());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();

    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));
    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    let app = build_router(
        config.clone(),
        store.clone(),
        crate::reconcile::ReconcileHandle::noop(),
        xray_health,
        cloudflared_health,
        node_runtime,
        crate::node_history::NodeHistoryHandle::from_config(&config),
        endpoint_probe,
        crate::node_egress_probe::NodeEgressProbeHandle::new_noop(
            cluster.node_id.clone(),
            store.clone(),
        ),
        cluster.clone(),
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
    );

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice",
              "cycle_policy_default": "by_user",
              "cycle_day_of_month_default": 1
            }),
        ))
        .await
        .unwrap();
    let created = body_json(res).await;
    let user_id = created["user_id"].as_str().unwrap().to_string();

    drop(app);

    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();
    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));
    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    let app = build_router(
        config.clone(),
        store.clone(),
        crate::reconcile::ReconcileHandle::noop(),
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
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
    );

    let res = app
        .oneshot(req_authed("GET", "/api/admin/users"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let items = listed["items"].as_array().unwrap();
    assert!(items.iter().any(|u| u["user_id"] == user_id));
}

#[tokio::test]
async fn vless_endpoint_creation_persists_reality_materials_and_derived_uuid_is_uuidv4() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap();

    let meta = &endpoint["meta"];
    let short_ids = meta["short_ids"].as_array().unwrap();
    assert_eq!(short_ids.len(), 1);
    let short_id = short_ids[0].as_str().unwrap();
    assert_eq!(short_id.len(), 16);
    assert!(short_id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(meta["active_short_id"], short_ids[0]);

    let priv_key = meta["reality_keys"]["private_key"].as_str().unwrap();
    let pub_key = meta["reality_keys"]["public_key"].as_str().unwrap();
    let priv_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(priv_key)
        .unwrap();
    let pub_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(pub_key)
        .unwrap();
    assert_eq!(priv_bytes.len(), 32);
    assert_eq!(pub_bytes.len(), 32);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({
              "display_name": "alice"
            }),
        ))
        .await
        .unwrap();
    let user = body_json(res).await;
    let user_id = user["user_id"].as_str().unwrap();
    let credential_epoch = user
        .get("credential_epoch")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .expect("cluster ca key pem");

    let uuid =
        crate::credentials::derive_vless_uuid(&cluster_ca_key_pem, user_id, credential_epoch)
            .expect("derive vless uuid");
    assert!(Uuid::parse_str(&uuid).is_ok());
    assert_eq!(uuid.chars().nth(14).unwrap(), '4');
    assert!(!is_ulid_string(&uuid));

    let email = crate::state::membership_xray_email(user_id, endpoint_id);
    assert_eq!(email, format!("m:{user_id}::{endpoint_id}"));
}

#[tokio::test]
async fn rotate_shortid_updates_persisted_meta_and_rejects_non_vless_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "vless_reality_vision_tcp",
              "port": 443,
              "reality": xp_test_fixtures::endpoint_reality()
            }),
        ))
        .await
        .unwrap();
    let endpoint = body_json(res).await;
    let endpoint_id = endpoint["endpoint_id"].as_str().unwrap().to_string();
    let before_active = endpoint["meta"]["active_short_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = app
        .clone()
        .oneshot(req_authed(
            "POST",
            &format!("/api/admin/endpoints/{endpoint_id}/rotate-shortid"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let rotated = body_json(res).await;
    assert_eq!(rotated["endpoint_id"], endpoint_id);
    assert_ne!(rotated["active_short_id"], before_active);
    assert_eq!(rotated["short_ids"].as_array().unwrap().len(), 2);

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/endpoints/{endpoint_id}"),
        ))
        .await
        .unwrap();
    let persisted = body_json(res).await;
    assert_eq!(
        persisted["meta"]["active_short_id"],
        rotated["active_short_id"]
    );
    assert_eq!(persisted["meta"]["short_ids"], rotated["short_ids"]);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "ss2022_2022_blake3_aes_128_gcm",
              "port": 8388
            }),
        ))
        .await
        .unwrap();
    let ss_endpoint = body_json(res).await;
    let ss_endpoint_id = ss_endpoint["endpoint_id"].as_str().unwrap();

    let res = app
        .oneshot(req_authed(
            "POST",
            &format!("/api/admin/endpoints/{ss_endpoint_id}/rotate-shortid"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn user_quota_summaries_include_membership_usage() {
    let tmp = TempDir::new().unwrap();
    let (_app, store) = app_with(&tmp, ReconcileHandle::noop());

    let local_node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node_id")
    };

    let user_id = {
        let mut store = store.lock().await;
        let user = store.create_user("User".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        crate::state::DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![endpoint.endpoint_id.clone()],
        }
        .apply(store.state_mut())
        .unwrap();
        let key = membership_key(&user.user_id, &endpoint.endpoint_id);
        store
            .apply_membership_usage_sample(
                &key,
                "cycle-start".to_string(),
                "cycle-end".to_string(),
                600,
                100,
                "seen".to_string(),
            )
            .unwrap();
        store.save().unwrap();
        user.user_id
    };

    let items = {
        let store = store.lock().await;
        super::build_local_user_quota_summaries(&store, &local_node_id).unwrap()
    };
    let user = items
        .iter()
        .find(|i| i.user_id == user_id)
        .expect("missing user summary");
    assert_eq!(
        user.quota_limit_kind,
        super::AdminUserQuotaLimitKind::Unlimited
    );
    assert_eq!(user.quota_limit_bytes, 0);
    assert_eq!(user.used_bytes, 700);
    assert_eq!(user.remaining_bytes, 0);
}

#[tokio::test]
async fn user_node_quota_status_includes_membership_usage() {
    let tmp = TempDir::new().unwrap();
    let (_app, store) = app_with(&tmp, ReconcileHandle::noop());

    let local_node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node_id")
    };

    let user_id = {
        let mut store = store.lock().await;
        // Force a deterministic UTC cycle window for stable tests.
        let node = store.get_node(&local_node_id).unwrap();
        let _ = store
            .upsert_node(Node {
                quota_reset: NodeQuotaReset::Monthly {
                    day_of_month: 1,
                    tz_offset_minutes: Some(0),
                },
                ..node
            })
            .unwrap();

        let user = store.create_user("User".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        crate::state::DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![endpoint.endpoint_id.clone()],
        }
        .apply(store.state_mut())
        .unwrap();

        let (cycle_start, cycle_end) = crate::cycle::current_cycle_window_at(
            crate::cycle::CycleTimeZone::FixedOffsetMinutes {
                tz_offset_minutes: 0,
            },
            1,
            chrono::Utc::now(),
        )
        .unwrap();
        let key = membership_key(&user.user_id, &endpoint.endpoint_id);
        store
            .apply_membership_usage_sample(
                &key,
                cycle_start.to_rfc3339(),
                cycle_end.to_rfc3339(),
                600,
                100,
                "seen".to_string(),
            )
            .unwrap();
        store.save().unwrap();
        user.user_id
    };

    let items = {
        let store = store.lock().await;
        super::build_local_user_node_quota_status(&store, &local_node_id, &user_id).unwrap()
    };
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.user_id, user_id);
    assert_eq!(item.node_id, local_node_id);
    assert_eq!(item.used_bytes, 700);
    assert_eq!(item.remaining_bytes, 0);
    assert_eq!(item.quota_reset_source, QuotaResetSource::Node);
    assert!(item.cycle_end_at.is_some());
}

#[tokio::test]
async fn user_node_quota_status_includes_usage_when_node_reset_is_unlimited() {
    let tmp = TempDir::new().unwrap();
    let (_app, store) = app_with(&tmp, ReconcileHandle::noop());

    let local_node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node_id")
    };

    let user_id = {
        let mut store = store.lock().await;
        let node = store.get_node(&local_node_id).unwrap();
        let _ = store
            .upsert_node(Node {
                quota_reset: NodeQuotaReset::Unlimited {
                    tz_offset_minutes: Some(0),
                },
                ..node
            })
            .unwrap();

        let user = store.create_user("User".to_string(), None).unwrap();
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        crate::state::DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![endpoint.endpoint_id.clone()],
        }
        .apply(store.state_mut())
        .unwrap();

        let key = membership_key(&user.user_id, &endpoint.endpoint_id);
        store
            .apply_membership_usage_sample(
                &key,
                "1970-01-01T00:00:00Z".to_string(),
                "9999-12-31T23:59:59Z".to_string(),
                600,
                100,
                "seen".to_string(),
            )
            .unwrap();
        store.save().unwrap();
        user.user_id
    };

    let items = {
        let store = store.lock().await;
        super::build_local_user_node_quota_status(&store, &local_node_id, &user_id).unwrap()
    };
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.user_id, user_id);
    assert_eq!(item.node_id, local_node_id);
    assert_eq!(item.used_bytes, 700);
    assert_eq!(item.remaining_bytes, 0);
    assert_eq!(item.quota_reset_source, QuotaResetSource::Node);
    assert!(item.cycle_end_at.is_none());
}

#[tokio::test]
async fn user_quota_summaries_ignore_memberships_for_missing_users() {
    let tmp = TempDir::new().unwrap();
    let (_app, store) = app_with(&tmp, ReconcileHandle::noop());

    let local_node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node_id")
    };

    {
        let mut store = store.lock().await;
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        store.state_mut().node_user_endpoint_memberships.insert(
            crate::state::NodeUserEndpointMembership {
                user_id: "missing-user".to_string(),
                node_id: xp_test_fixtures::node_id_fixture588().to_owned(),
                endpoint_id: xp_test_fixtures::endpoint_id_fixture456().to_owned(),
            },
        );
        let key = membership_key("missing-user", &endpoint.endpoint_id);
        store
            .apply_membership_usage_sample(
                &key,
                "cycle-start".to_string(),
                "cycle-end".to_string(),
                600,
                100,
                "seen".to_string(),
            )
            .unwrap();
        store.save().unwrap();
    }

    let items = {
        let store = store.lock().await;
        super::build_local_user_quota_summaries(&store, &local_node_id).unwrap()
    };
    assert!(items.iter().all(|i| i.user_id != "missing-user"));
}

#[tokio::test]
async fn user_node_quota_status_returns_404_for_missing_user() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .oneshot(req_authed(
            "GET",
            "/api/admin/users/missing-user/node-quotas/status?scope=local",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let json = body_json(res).await;
    assert_eq!(json["error"]["code"], "not_found");
}

#[tokio::test]
async fn admin_list_endpoints_ignores_offline_nodes_when_probe_participants_are_complete() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let endpoint_id = {
        let mut store = store.lock().await;
        let local_node_id = store.list_nodes()[0].node_id.clone();
        add_cluster_node(
            &mut store,
            xp_test_fixtures::secondary_node_id(),
            xp_test_fixtures::secondary_node_name,
        );
        add_cluster_node(
            &mut store,
            xp_test_fixtures::tertiary_node_id(),
            xp_test_fixtures::tertiary_node_name,
        );
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                443,
                json!({}),
            )
            .unwrap();
        let hour = probe_hour_now();
        store
            .state_mut()
            .endpoint_probe_participants_by_hour
            .insert(
                hour.clone(),
                std::collections::BTreeSet::from([
                    xp_test_fixtures::secondary_node_id().to_owned(),
                    xp_test_fixtures::tertiary_node_id().to_owned(),
                ]),
            );
        let bucket = store
            .state_mut()
            .endpoint_probe_history
            .entry(endpoint.endpoint_id.clone())
            .or_default()
            .hours
            .entry(hour)
            .or_default();
        bucket.by_node.insert(
            xp_test_fixtures::secondary_node_id().to_owned(),
            endpoint_probe_sample(true, false, Some(120)),
        );
        bucket.by_node.insert(
            xp_test_fixtures::tertiary_node_id().to_owned(),
            endpoint_probe_sample(true, false, Some(140)),
        );
        store.save().unwrap();
        endpoint.endpoint_id
    };

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/endpoints"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let items = body["items"].as_array().unwrap();
    let endpoint = items
        .iter()
        .find(|item| item["endpoint_id"] == endpoint_id)
        .expect("endpoint listed");
    let slots = endpoint["probe"]["slots"].as_array().unwrap();
    let latest = slots.last().expect("latest slot");
    assert_eq!(latest["status"], "up");
    assert_eq!(endpoint["probe"]["latest_latency_ms_p50"], 140);
}

#[tokio::test]
async fn admin_get_endpoint_probe_history_returns_participant_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let endpoint_id = {
        let mut store = store.lock().await;
        let local_node_id = store.list_nodes()[0].node_id.clone();
        add_cluster_node(
            &mut store,
            xp_test_fixtures::secondary_node_id(),
            xp_test_fixtures::secondary_node_name,
        );
        add_cluster_node(
            &mut store,
            xp_test_fixtures::tertiary_node_id(),
            xp_test_fixtures::tertiary_node_name,
        );
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                443,
                json!({}),
            )
            .unwrap();
        let hour = probe_hour_now();
        store
            .state_mut()
            .endpoint_probe_participants_by_hour
            .insert(
                hour.clone(),
                std::collections::BTreeSet::from([
                    local_node_id.clone(),
                    xp_test_fixtures::secondary_node_id().to_owned(),
                ]),
            );
        let bucket = store
            .state_mut()
            .endpoint_probe_history
            .entry(endpoint.endpoint_id.clone())
            .or_default()
            .hours
            .entry(hour)
            .or_default();
        bucket
            .by_node
            .insert(local_node_id, endpoint_probe_sample(true, false, Some(111)));
        bucket.by_node.insert(
            xp_test_fixtures::secondary_node_id().to_owned(),
            endpoint_probe_sample(false, false, None),
        );
        store.save().unwrap();
        endpoint.endpoint_id
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=1"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["participating_nodes"], 2);
    assert_eq!(body["expected_nodes"], 2);
    let slot = &body["slots"][0];
    assert_eq!(slot["participating_nodes"], 2);
    assert_eq!(slot["sample_count"], 2);
    assert_eq!(slot["status"], "degraded");
}

#[tokio::test]
async fn admin_get_endpoint_probe_history_infers_legacy_participants_from_hour_wide_samples() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let endpoint_id = {
        let mut store = store.lock().await;
        let local_node_id = store.list_nodes()[0].node_id.clone();
        add_cluster_node(
            &mut store,
            xp_test_fixtures::secondary_node_id(),
            xp_test_fixtures::secondary_node_name,
        );
        add_cluster_node(
            &mut store,
            xp_test_fixtures::tertiary_node_id(),
            xp_test_fixtures::tertiary_node_name,
        );
        let endpoint = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                443,
                json!({}),
            )
            .unwrap();
        let sibling = store
            .create_endpoint(
                local_node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8443,
                json!({}),
            )
            .unwrap();
        let hour = probe_hour_now();
        store
            .state_mut()
            .endpoint_probe_history
            .entry(endpoint.endpoint_id.clone())
            .or_default()
            .hours
            .entry(hour.clone())
            .or_default()
            .by_node
            .insert(local_node_id, endpoint_probe_sample(true, false, Some(101)));
        store
            .state_mut()
            .endpoint_probe_history
            .entry(sibling.endpoint_id)
            .or_default()
            .hours
            .entry(hour)
            .or_default()
            .by_node
            .insert(
                xp_test_fixtures::secondary_node_id().to_owned(),
                endpoint_probe_sample(true, false, Some(102)),
            );
        store.save().unwrap();
        endpoint.endpoint_id
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=1"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body["participating_nodes"], 2);
    assert_eq!(body["expected_nodes"], 2);
    let slot = &body["slots"][0];
    assert_eq!(slot["participating_nodes"], 2);
    assert_eq!(slot["sample_count"], 1);
    assert_eq!(slot["status"], "missing");
}

mod endpoint_test_fixtures;
use endpoint_test_fixtures::test_vless_meta;

#[tokio::test]
async fn endpoint_canary_probe_url_omits_default_port() {
    let node = Node {
        node_id: xp_test_fixtures::label_n1().to_owned(),
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: xp_test_fixtures::label_node_afixture_test_variant2().to_owned(),
        api_base_url: xp_test_fixtures::url_https_node_afixture_test().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: Default::default(),
    };
    let endpoint = crate::domain::Endpoint {
        endpoint_id: xp_test_fixtures::label_vless1().to_owned(),
        node_id: xp_test_fixtures::label_n1().to_owned(),
        tag: xp_test_fixtures::endpoint_tag_fixture593().to_owned(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port: 443,
        meta: test_vless_meta(true),
    };
    assert_eq!(
        super::endpoint_canary_probe_url(&node, &endpoint).unwrap(),
        format!(
            "https://{}/generate_204",
            xp_test_fixtures::label_node_afixture_test_variant2().trim_end_matches('.')
        )
    );
}

#[tokio::test]
async fn endpoint_canary_probe_url_includes_non_default_port() {
    let node = Node {
        node_id: xp_test_fixtures::label_n1().to_owned(),
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: xp_test_fixtures::label_node_afixture_test().to_owned(),
        api_base_url: xp_test_fixtures::url_https_node_afixture_test().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: Default::default(),
    };
    let endpoint = crate::domain::Endpoint {
        endpoint_id: xp_test_fixtures::label_vless1().to_owned(),
        node_id: xp_test_fixtures::label_n1().to_owned(),
        tag: xp_test_fixtures::endpoint_tag_fixture593().to_owned(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port: 8443,
        meta: test_vless_meta(true),
    };
    assert_eq!(
        super::endpoint_canary_probe_url(&node, &endpoint).unwrap(),
        format!(
            "https://{}:8443/generate_204",
            xp_test_fixtures::label_node_afixture_test()
        )
    );
}

#[tokio::test]
async fn endpoint_canary_probe_url_rejects_loopback_access_host() {
    let node = Node {
        node_id: xp_test_fixtures::label_n1().to_owned(),
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: xp_test_fixtures::address_loopback().to_owned(),
        api_base_url: xp_test_fixtures::url_https_node_afixture_test().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: Default::default(),
    };
    let endpoint = crate::domain::Endpoint {
        endpoint_id: xp_test_fixtures::label_vless1().to_owned(),
        node_id: xp_test_fixtures::label_n1().to_owned(),
        tag: xp_test_fixtures::endpoint_tag_fixture593().to_owned(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port: 443,
        meta: test_vless_meta(true),
    };

    let err = super::endpoint_canary_probe_url(&node, &endpoint).unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert!(err.message.contains("loopback access_host"));
}

#[tokio::test]
async fn run_endpoint_canary_probe_url_reports_204_success() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/generate_204"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let out = super::run_endpoint_canary_probe_url(
        &client,
        "n1",
        format!("{}/generate_204", server.uri()),
    )
    .await;
    assert_eq!(out.node_id, "n1");
    assert!(out.ok);
    assert_eq!(out.status, Some(204));
    assert_eq!(out.error, None);
}

#[tokio::test]
async fn run_endpoint_canary_probe_url_reports_non_204_failure() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/generate_204"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let out = super::run_endpoint_canary_probe_url(
        &client,
        "n1",
        format!("{}/generate_204", server.uri()),
    )
    .await;
    assert_eq!(out.node_id, "n1");
    assert!(!out.ok);
    assert_eq!(out.status, Some(200));
    assert_eq!(out.error.as_deref(), Some("expected 204, got 200"));
}

#[tokio::test]
async fn admin_canary_probe_rejects_non_vless_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let endpoint_id = {
        let mut store = store.lock().await;
        let local_node_id = store.list_nodes()[0].node_id.clone();
        store
            .create_endpoint(
                local_node_id,
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap()
            .endpoint_id
    };

    let res = app
        .oneshot(req_authed(
            "POST",
            &format!("/api/admin/endpoints/{endpoint_id}/canary-probe"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn admin_canary_probe_rejects_manual_vless_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());

    let endpoint_id = {
        let mut store = store.lock().await;
        let local_node_id = store.list_nodes()[0].node_id.clone();
        store
            .create_endpoint(
                local_node_id,
                EndpointKind::VlessRealityVisionTcp,
                443,
                test_vless_meta(false),
            )
            .unwrap()
            .endpoint_id
    };

    let res = app
        .oneshot(req_authed(
            "POST",
            &format!("/api/admin/endpoints/{endpoint_id}/canary-probe"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("managed VLESS")
    );
}

#[tokio::test]
async fn endpoint_probe_run_status_shows_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("POST", "/api/admin/endpoints/probe/run"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let started = body_json(res).await;
    let run_id = started["run_id"].as_str().unwrap().to_string();

    // The probe runner might finish quickly when there are no endpoints. Poll a few times to
    // avoid flaky timing assumptions.
    for _ in 0..20 {
        let res = app
            .clone()
            .oneshot(req_authed(
                "GET",
                &format!("/api/admin/endpoints/probe/runs/{run_id}"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let status = body_json(res).await;

        assert_eq!(status["run_id"].as_str().unwrap(), run_id);
        let nodes = status["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert!(!nodes[0]["node_id"].as_str().unwrap().is_empty());

        let overall = status["status"].as_str().unwrap();
        if overall == "finished" || overall == "failed" {
            let progress = nodes[0]["progress"].as_object().unwrap();
            assert_eq!(progress["run_id"].as_str().unwrap(), run_id);
            assert!(!progress["hour"].as_str().unwrap().is_empty());
            assert!(!progress["config_hash"].as_str().unwrap().is_empty());
            assert!(!progress["updated_at"].as_str().unwrap().is_empty());
            return;
        }

        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    panic!("timeout waiting for endpoint probe run status to finish");
}

#[tokio::test]
async fn endpoint_probe_run_events_streams_sse() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("POST", "/api/admin/endpoints/probe/run"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let started = body_json(res).await;
    let run_id = started["run_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/endpoints/probe/runs/{run_id}/events"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type: {content_type}"
    );

    let body = body_text(res).await;
    assert!(body.contains("event: hello"), "missing hello event: {body}");
    assert!(
        body.contains(&format!("\"run_id\":\"{run_id}\"")),
        "missing run_id in body: {body}"
    );
    assert!(
        body.contains("event: progress"),
        "missing progress event: {body}"
    );
}

#[tokio::test]
async fn reality_domains_list_returns_seeded_items() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/reality-domains"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let items = body["items"].as_array().unwrap();
    assert!(items.len() >= 2);

    let server_names: Vec<&str> = items
        .iter()
        .filter_map(|v| v.get("server_name").and_then(|s| s.as_str()))
        .collect();
    assert!(server_names.contains(&"cdn-a.example.test"));
    assert!(server_names.contains(&"cdn-b.example.test"));
}

#[tokio::test]
async fn reality_domains_crud_and_reorder_works() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/reality-domains",
            json!({
              "server_name": xp_test_fixtures::primary_host(),
              "disabled_node_ids": [node_id]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let domain_id = created["domain_id"].as_str().unwrap().to_string();
    assert!(is_ulid_string(&domain_id));

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/reality-domains"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let items = listed["items"].as_array().unwrap();
    assert!(items.iter().any(|d| d["domain_id"] == domain_id));

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PATCH",
            &format!("/api/admin/reality-domains/{domain_id}"),
            json!({
              "disabled_node_ids": []
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let patched = body_json(res).await;
    assert_eq!(patched["domain_id"], domain_id);
    assert_eq!(patched["disabled_node_ids"].as_array().unwrap().len(), 0);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/reality-domains"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let items = listed["items"].as_array().unwrap();
    let original_ids: Vec<String> = items
        .iter()
        .filter_map(|d| {
            d.get("domain_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    let mut desired_ids = original_ids.clone();
    desired_ids.reverse();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/reality-domains/reorder",
            json!({ "domain_ids": desired_ids }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/reality-domains"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let reordered = listed["items"].as_array().unwrap();
    let got_ids: Vec<String> = reordered
        .iter()
        .filter_map(|d| {
            d.get("domain_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .collect();
    assert_eq!(got_ids, original_ids.into_iter().rev().collect::<Vec<_>>());

    let res = app
        .clone()
        .oneshot(req_authed(
            "DELETE",
            &format!("/api/admin/reality-domains/{domain_id}"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/reality-domains"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let listed = body_json(res).await;
    let items = listed["items"].as_array().unwrap();
    assert!(!items.iter().any(|d| d["domain_id"] == domain_id));
}

#[tokio::test]
async fn reality_domains_reject_invalid_server_names() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);

    for server_name in [
        "cc.c",
        "localhost",
        "https://example.com",
        "example.com:443",
    ] {
        let res = app
            .clone()
            .oneshot(req_authed_json(
                "POST",
                "/api/admin/reality-domains",
                json!({ "server_name": server_name }),
            ))
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "server_name should be rejected: {server_name}"
        );
        let body = body_json(res).await;
        assert_eq!(body["error"]["code"], "invalid_request");
    }
}
