use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::util::ServiceExt;

use super::{ReconcileHandle, TEST_ADMIN_TOKEN, app_with_config, test_config};

const SCRAPE_TOKEN: &str = "metrics-scrape-token-0123456789abcdef";
const CAPABILITY: &str = crate::metrics_publication::METRICS_SCRAPE_CAPABILITY;
const ADMIN_TOKEN: &str = TEST_ADMIN_TOKEN;

fn scrape_token_hash() -> String {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};

    // Keep the fixture cheap; the verifier accepts any low-memory argon2id profile.
    let params = Params::new(32, 1, 1, None).expect("argon2 params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt = SaltString::encode_b64(b"xp-scrape-salt").expect("salt");
    argon2
        .hash_password(SCRAPE_TOKEN.as_bytes(), &salt)
        .expect("hash_password")
        .to_string()
}

fn scrape_app(tmp: &tempfile::TempDir, hash: String) -> axum::Router {
    scrape_app_with_monitor(tmp, hash).0
}

fn scrape_app_without_resource_worker(tmp: &tempfile::TempDir, hash: String) -> axum::Router {
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = hash;
    super::app_with_config_without_resource_worker(tmp, ReconcileHandle::noop(), config).0
}

fn scrape_app_with_monitor(
    tmp: &tempfile::TempDir,
    hash: String,
) -> (
    axum::Router,
    crate::resource_monitoring::ResourceMonitorHandle,
) {
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = hash;
    let (router, _store, monitor) = app_with_config(tmp, ReconcileHandle::noop(), config);
    (router, monitor)
}

fn get(uri: &str, bearer: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    if let Some(bearer) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    builder.body(Body::empty()).unwrap()
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn a_padded_admin_hash_is_not_a_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    // /etc/xp/xp.env and Compose values arrive verbatim, so padding must not disguise the copy.
    config.metrics_scrape_token_hash = format!("  {}\n", config.admin_token_hash);
    let app = app_with_config(&tmp, ReconcileHandle::noop(), config).0;

    let response = app
        .oneshot(get("/api/metrics", Some(ADMIN_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_scrape_hash_equal_to_the_admin_hash_stays_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    // The admin hash is a valid PHC string, so only the duplicate rule can keep the surface off.
    config.metrics_scrape_token_hash = config.admin_token_hash.clone();
    let app = app_with_config(&tmp, ReconcileHandle::noop(), config).0;

    // The plaintext behind that hash authenticates on the admin surface; it must not scrape.
    let response = app
        .oneshot(get("/api/metrics", Some(ADMIN_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response)
            .await
            .pointer("/error/code")
            .and_then(Value::as_str),
        Some("metrics_publication_disabled")
    );
}

#[tokio::test]
async fn an_unverifiable_scrape_hash_stays_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    // A m=65536 PHC parses as argon2id, but the verifier rejects every attempt: advertising it
    // would publish a target that can only answer 401.
    config.metrics_scrape_token_hash = concat!(
        "$argon2id$v=19$m=65536,t=3,p=1$TqOws+M/ypxKCmnVcbWAdg$",
        "VlLbEUvXvoESmlktijJp9QYD/jJklIIljA1vuce9P+k"
    )
    .to_string();
    let app = app_with_config(&tmp, ReconcileHandle::noop(), config).0;

    let response = app
        .oneshot(get("/api/metrics", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unconfigured_node_hides_both_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app(&tmp, String::new());
    for uri in ["/api/metrics", "/api/metrics/targets"] {
        let response = app
            .clone()
            .oneshot(get(uri, Some(SCRAPE_TOKEN), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        let body = body_json(response).await;
        assert_eq!(
            body.pointer("/error/code").and_then(Value::as_str),
            Some("metrics_publication_disabled"),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn admin_token_and_missing_credential_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app(&tmp, scrape_token_hash());
    for bearer in [None, Some(ADMIN_TOKEN), Some("wrong-scrape-token")] {
        for uri in ["/api/metrics", "/api/metrics/targets"] {
            let response = app.clone().oneshot(get(uri, bearer, None)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "bearer {bearer:?} must not authorize {uri}"
            );
            let body = body_json(response).await;
            assert_eq!(
                body.pointer("/error/code").and_then(Value::as_str),
                Some("unauthorized")
            );
            assert_eq!(
                body.pointer("/error/message").and_then(Value::as_str),
                Some("missing or invalid authorization token")
            );
        }
    }
}

#[tokio::test]
async fn scrape_credential_renders_prometheus_text_without_browser_cors() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app_without_resource_worker(&tmp, scrape_token_hash());
    let response = app
        .clone()
        .oneshot(get(
            "/api/metrics",
            Some(SCRAPE_TOKEN),
            Some("https://xp.ivanli.cc"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    assert!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = body_text(response).await;
    assert!(body.contains("# TYPE xp_metrics_info gauge"));
    assert!(body.contains("xp_metrics_capture_suspended"));
    for family in [
        "xp_history_buffer_entries",
        "xp_history_buffer_bytes",
        "xp_history_buffer_capacity_entries",
        "xp_history_buffer_capacity_bytes",
        "xp_history_buffer_dropped_oldest_total",
        "xp_history_buffer_dropped_oldest_bytes_total",
        "xp_history_buffer_last_drop_timestamp_seconds",
    ] {
        assert!(
            body.contains(&format!("{family}{{store=\"uptime\"}}")),
            "missing {family} for uptime"
        );
        assert!(
            body.contains(&format!("{family}{{store=\"resource\"}}")),
            "missing {family} for resource"
        );
        assert!(
            body.contains(&format!("{family}{{store=\"tcp\"}}")),
            "missing {family} for tcp"
        );
    }
    for counter in [
        "xp_history_buffer_dropped_oldest_total",
        "xp_history_buffer_dropped_oldest_bytes_total",
    ] {
        assert!(body.contains(&format!("# TYPE {counter} counter\n")));
    }
    assert!(body.contains("# TYPE xp_history_buffer_entries gauge\n"));
    assert!(body.contains("xp_history_buffer_last_drop_timestamp_seconds{store=\"uptime\"} 0\n"));
    // No sample has been published, so the handler must not fall back to a synthetic unsupported
    // snapshot: that would add capability rows the contract reserves for a real sample.
    assert!(!body.contains("xp_metrics_capability"));
    assert!(!body.contains("xp_resource_"));
    // Node identity travels as a scrape target label, never as a series label.
    assert!(!body.contains("node=\""));
}

#[tokio::test]
async fn scrape_omits_unavailable_buffer_store_series() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app_without_resource_worker(&tmp, scrape_token_hash());
    crate::tcp_connection_history::clear_buffer_cache_for(tmp.path());
    let response = app
        .oneshot(get("/api/metrics", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(body.contains("xp_history_buffer_entries{store=\"uptime\"}"));
    assert!(body.contains("xp_history_buffer_entries{store=\"resource\"}"));
    assert!(!body.contains("store=\"tcp\""));
}

#[tokio::test]
async fn scrape_credential_serves_the_current_resource_sample() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, monitor) = scrape_app_with_monitor(&tmp, scrape_token_hash());
    monitor.sample_once().await;
    assert!(
        monitor.latest().await.is_some(),
        "sample_once must publish a sample"
    );

    let response = app
        .oneshot(get("/api/metrics", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    // Rendering without a sample drops both families below, so a route that dropped the snapshot
    // cannot produce this body. The monitor's own ticker also samples, so the values are compared
    // by shape rather than by equality with one reading.
    assert_ne!(
        body,
        crate::metrics_publication::render(None, crate::version::VERSION)
    );
    assert!(body.contains("xp_metrics_sample_timestamp_seconds "));
    assert!(body.contains("xp_metrics_capability{metric="));
}

#[tokio::test]
async fn capabilities_advertise_the_scrape_surface_only_when_configured() {
    for (hash, expected) in [(String::new(), false), (scrape_token_hash(), true)] {
        let tmp = tempfile::tempdir().unwrap();
        let app = scrape_app(&tmp, hash);
        let response = app
            .oneshot(get("/api/capabilities", None, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let listed = body
            .pointer("/capabilities")
            .and_then(Value::as_array)
            .expect("capabilities array")
            .iter()
            .filter_map(Value::as_str)
            .any(|capability| capability == CAPABILITY);
        assert_eq!(listed, expected, "hash configured: {expected}");
    }
}

#[tokio::test]
async fn target_directory_advertises_an_eligible_node() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = scrape_token_hash();
    config.api_base_url = xp_test_fixtures::primary_api_url().to_owned();
    // Eligibility needs a registered HTTPS origin; the fixture default is already one, and this
    // line keeps the requirement visible instead of relying on it.
    let (router, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);

    let node_id = {
        let store = store.lock().await;
        let nodes = store.list_nodes();
        assert_eq!(nodes.len(), 1, "the test cluster holds one node");
        nodes[0].node_id.clone()
    };
    let report = crate::capability_evidence::NodeCapabilityReport::new(
        crate::version::VERSION,
        vec![CAPABILITY.to_string()],
        xp_test_fixtures::baseline_timestamp().to_owned(),
    );
    let note =
        crate::capability_evidence::encode_capability_report_note(&node_id, &report).unwrap();
    store
        .lock()
        .await
        .apply_command_and_save(crate::state::DesiredStateCommand::CompatNoop { note })
        .unwrap();

    let response = router
        .oneshot(get("/api/metrics/targets", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    // A handler that looked the report up by the wrong key, or skipped the store, answers [].
    let groups = body.as_array().expect("target array");
    assert_eq!(groups.len(), 1, "{body}");
    assert_eq!(groups[0]["labels"]["node"], node_id.as_str());
    assert_eq!(groups[0]["targets"][0], "node-a.fixture.test:443");
}

#[tokio::test]
async fn target_directory_is_an_empty_json_array_without_eligible_nodes() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app(&tmp, scrape_token_hash());
    let response = app
        .oneshot(get(
            "/api/metrics/targets",
            Some(SCRAPE_TOKEN),
            Some("https://xp.ivanli.cc"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(body_json(response).await, Value::Array(Vec::new()));
}
