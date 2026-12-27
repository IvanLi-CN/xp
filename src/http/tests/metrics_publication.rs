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
const HISTORY_CAPABILITY: &str = crate::metrics_publication::HISTORY_METRICS_SCRAPE_CAPABILITY;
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
async fn scrape_renders_persisted_runtime_restart_events() {
    let tmp = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now();
    let occurred_unix = now.timestamp();
    let persisted = serde_json::json!({
        "schema_version": 1,
        "node_id": xp_test_fixtures::identifier_ulid_d(),
        "components": [],
        "ingress_runtime": null,
        "slots": [],
        "events": [{
            "event_id": "event-1",
            "occurred_at": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "component": "xray",
            "kind": "restart_requested",
            "message": "restart requested",
            "to_status": "up"
        }]
    });
    std::fs::write(
        tmp.path().join("service_runtime.json"),
        serde_json::to_vec(&persisted).unwrap(),
    )
    .unwrap();
    let app = scrape_app(&tmp, scrape_token_hash());
    let response = app
        .oneshot(get("/api/metrics", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(
        body.contains(&format!(
            "xp_runtime_component_event_timestamp_seconds{{\
            component=\"xray\",kind=\"restart_requested\",status=\"up\"}} {occurred_unix}\n"
        )),
        "{body}"
    );
}

#[tokio::test]
async fn scrape_renders_all_retained_runtime_restart_events() {
    let tmp = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now();
    let newest = now.timestamp();
    let older = (now - chrono::Duration::seconds(1_000)).timestamp();
    let events = (0..51)
        .map(|index| {
            let occurred = if index == 50 {
                now
            } else {
                now - chrono::Duration::seconds(1_000)
            };
            serde_json::json!({
                "event_id": format!("event-{index}"),
                "occurred_at": occurred.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "component": "xray",
                "kind": "restart_requested",
                "message": "restart requested",
                "to_status": "up"
            })
        })
        .collect::<Vec<_>>();
    let persisted = serde_json::json!({
        "schema_version": 1,
        "node_id": xp_test_fixtures::identifier_ulid_d(),
        "components": [],
        "ingress_runtime": null,
        "slots": [],
        "events": events
    });
    std::fs::write(
        tmp.path().join("service_runtime.json"),
        serde_json::to_vec(&persisted).unwrap(),
    )
    .unwrap();
    let app = scrape_app(&tmp, scrape_token_hash());
    let response = app
        .oneshot(get("/api/metrics", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    let expected = format!(
        concat!(
            "xp_runtime_component_event_timestamp_seconds{{",
            "component=\"xray\",kind=\"restart_requested\",status=\"up\"}} {newest}\n"
        ),
        newest = newest
    );
    assert!(
        body.contains(&expected),
        "newest retained event missing (older={older}): {body}"
    );
}

#[tokio::test]
async fn head_scrape_does_not_consume_replay_state() {
    let tmp = tempfile::tempdir().unwrap();
    let replay = serde_json::json!({
        "last_resource_bucket": 0,
        "resource_rollups": [{
            "node_id": xp_test_fixtures::primary_node_id(),
            "bucket_start_unix_seconds": 1_765_000_020,
            "expected_samples": 4,
            "captured_samples": 4,
            "capability": "supported",
            "values": {
                "domain.cpu_busy_percent": {
                    "min": 1.0,
                    "mean": 2.0,
                    "max": 3.0,
                    "last": 4.0,
                    "counter_delta": null,
                    "capability": "supported"
                }
            }
        }]
    });
    std::fs::write(
        tmp.path().join("metrics-replay.json"),
        serde_json::to_vec(&replay).unwrap(),
    )
    .unwrap();
    let app = scrape_app_without_resource_worker(&tmp, scrape_token_hash());
    let head = Request::builder()
        .method(Method::HEAD)
        .uri("/api/metrics")
        .header(header::AUTHORIZATION, format!("Bearer {SCRAPE_TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(head).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_text(response).await.is_empty());

    let response = app
        .oneshot(get("/api/metrics", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(
        body.contains("xp_resource_rollup_capability{capability=\"supported\"} 1 1765000020000"),
        "HEAD consumed replay state: {body}"
    );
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
async fn unconfigured_node_hides_all_scrape_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app(&tmp, String::new());
    for uri in [
        "/api/metrics",
        "/api/metrics/endpoints",
        "/api/metrics/monitors",
        "/api/metrics/targets",
    ] {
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
        for uri in [
            "/api/metrics",
            "/api/metrics/endpoints",
            "/api/metrics/monitors",
            "/api/metrics/targets",
        ] {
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
    // No sample has been published, so the handler must not fall back to a synthetic unsupported
    // snapshot: that would add capability rows the contract reserves for a real sample.
    assert!(!body.contains("xp_metrics_capability"));
    assert!(!body.contains("xp_resource_"));
    // Node identity travels as a scrape target label, never as a series label.
    assert!(!body.contains("node=\""));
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
async fn scrape_credential_serves_endpoint_and_monitor_paths_without_browser_cors() {
    let tmp = tempfile::tempdir().unwrap();
    let app = scrape_app(&tmp, scrape_token_hash());
    for uri in ["/api/metrics/endpoints", "/api/metrics/monitors"] {
        let response = app
            .clone()
            .oneshot(get(uri, Some(SCRAPE_TOKEN), Some("https://xp.ivanli.cc")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/plain; version=0.0.4; charset=utf-8"),
            "{uri}"
        );
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "{uri}"
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store"),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn scrape_credential_serves_seeded_endpoint_and_monitor_metrics() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = scrape_token_hash();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
                tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8388,
                meta: serde_json::json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        crate::state::DesiredStateCommand::AppendEndpointProbeSamples {
            hour: xp_test_fixtures::probe_hour().to_string(),
            from_node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
            samples: vec![crate::state::EndpointProbeAppendSample {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                ok: true,
                skipped: false,
                checked_at: xp_test_fixtures::baseline_timestamp().to_string(),
                latency_ms: xp_test_fixtures::optional_low_latency(),
                target_id: None,
                target_url: None,
                error: None,
                config_hash: xp_test_fixtures::primary_probe_config_hash().to_string(),
            }],
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let monitor = crate::uptime_monitor::ServiceMonitor {
        monitor_id: "monitor-a".to_string(),
        name: "monitor-a".to_string(),
        target: crate::uptime_monitor::MonitorTarget::Ping {
            host: xp_test_fixtures::primary_host().to_string(),
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy::default(),
        lifecycle: crate::uptime_monitor::MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 0,
    };
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::CreateServiceMonitor {
            monitor: monitor.clone(),
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let uptime = crate::uptime_runtime::UptimeHandle::load(tmp.path()).unwrap();
    let now = chrono::Utc::now().timestamp().max(0) as u64;
    let slot = now / 60 * 60;
    uptime
        .record(crate::uptime_monitor::Observation {
            monitor_id: "monitor-a".to_string(),
            revision: 1,
            observer_node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
            observer_set_node_ids: vec![xp_test_fixtures::identifier_ulid_d().to_string()],
            expected_observer_count: 1,
            slot_unix_seconds: slot,
            observed_at_unix_seconds: now,
            outcome: crate::uptime_monitor::ObservationOutcome::Success,
            error: None,
            latency_ms: xp_test_fixtures::optional_low_latency(),
            status_code: None,
            packet_loss_percent: 0,
            ad_hoc: false,
        })
        .await
        .unwrap();
    let gap_slot = slot.saturating_sub(60);
    uptime
        .record_capture_gap(
            &monitor,
            xp_test_fixtures::identifier_ulid_d().to_string(),
            vec![xp_test_fixtures::identifier_ulid_d().to_string()],
            gap_slot,
        )
        .await
        .unwrap();

    let response = app
        .clone()
        .oneshot(get("/api/metrics/endpoints", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let endpoints = body_text(response).await;
    assert!(endpoints.contains(&format!(
        "xp_endpoint_probe_success{{endpoint_id=\"{}\"}} 1",
        xp_test_fixtures::primary_endpoint_id()
    )));

    let response = app
        .clone()
        .oneshot(get("/api/metrics/monitors", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let monitors = body_text(response).await;
    assert!(
        monitors
            .contains("xp_service_monitor_result{monitor_id=\"monitor-a\",result=\"success\"} 1")
    );
    assert!(monitors.contains(&format!(
        "xp_service_monitor_expected_slot{{monitor_id=\"monitor-a\"}} 1 {}",
        gap_slot.saturating_mul(1_000)
    )));
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::DeleteServiceMonitor {
            monitor_id: "monitor-a".to_string(),
            expected_revision: 1,
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let response = app
        .oneshot(get("/api/metrics/monitors", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let monitors = body_text(response).await;
    assert!(!monitors.contains("monitor-a"), "{monitors}");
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
async fn monitor_capture_gap_lookback_uses_configured_window() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = scrape_token_hash();
    config.prometheus_query_max_window_days = 365;
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let monitor = crate::uptime_monitor::ServiceMonitor {
        monitor_id: "monitor-a".to_string(),
        name: "monitor-a".to_string(),
        target: crate::uptime_monitor::MonitorTarget::Ping {
            host: xp_test_fixtures::primary_host().to_string(),
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy::default(),
        lifecycle: crate::uptime_monitor::MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 0,
    };
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::CreateServiceMonitor {
            monitor: monitor.clone(),
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let uptime = crate::uptime_runtime::UptimeHandle::load(tmp.path()).unwrap();
    let old_gap_slot = chrono::Utc::now()
        .timestamp()
        .saturating_sub(100 * 86_400)
        .div_euclid(60)
        * 60;
    let recent_gap_slot = chrono::Utc::now()
        .timestamp()
        .saturating_sub(600)
        .div_euclid(60)
        * 60;
    uptime
        .record_capture_gap(
            &monitor,
            xp_test_fixtures::identifier_ulid_d().to_string(),
            vec![xp_test_fixtures::identifier_ulid_d().to_string()],
            u64::try_from(old_gap_slot).unwrap(),
        )
        .await
        .unwrap();
    uptime
        .record_capture_gap(
            &monitor,
            xp_test_fixtures::identifier_ulid_d().to_string(),
            vec![xp_test_fixtures::identifier_ulid_d().to_string()],
            u64::try_from(recent_gap_slot).unwrap(),
        )
        .await
        .unwrap();
    let response = app
        .oneshot(get("/api/metrics/monitors", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(
        body.contains(&format!(
            "xp_service_monitor_expected_slot{{monitor_id=\"monitor-a\"}} 1 {}",
            recent_gap_slot.saturating_mul(1_000)
        )),
        "{body}"
    );
    assert!(
        body.contains("xp_service_monitor_capture_gap_truncated{monitor_id=\"monitor-a\"} 1"),
        "{body}"
    );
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
        vec![CAPABILITY.to_string(), HISTORY_CAPABILITY.to_string()],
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
    assert_eq!(groups.len(), 3, "{body}");
    assert_eq!(groups[0]["labels"]["node"], node_id.as_str());
    assert_eq!(groups[0]["targets"][0], "node-a.fixture.test:443");
    assert_eq!(groups[0]["labels"]["__metrics_path__"], "/api/metrics");
    for (index, path) in [
        (0, "/api/metrics"),
        (1, "/api/metrics/endpoints"),
        (2, "/api/metrics/monitors"),
    ] {
        let labels = &groups[index]["labels"];
        assert_eq!(labels["__metrics_path__"], path);
        assert_eq!(labels["metrics_path"], path);
        assert_eq!(labels["__scheme__"], "https");
        assert_eq!(labels["node"], node_id.as_str());
        assert!(labels["cluster"].as_str().is_some());
        assert!(labels["node_name"].as_str().is_some());
        assert_eq!(groups[index]["targets"][0], "node-a.fixture.test:443");
    }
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

#[tokio::test]
async fn scrape_skips_endpoint_probe_sample_with_invalid_checked_at() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = scrape_token_hash();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
                tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8388,
                meta: serde_json::json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        crate::state::DesiredStateCommand::AppendEndpointProbeSamples {
            hour: xp_test_fixtures::probe_hour().to_string(),
            from_node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
            samples: vec![crate::state::EndpointProbeAppendSample {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                ok: true,
                skipped: false,
                checked_at: "not-a-timestamp".to_string(),
                latency_ms: xp_test_fixtures::optional_low_latency(),
                target_id: None,
                target_url: None,
                error: None,
                config_hash: xp_test_fixtures::primary_probe_config_hash().to_string(),
            }],
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let response = app
        .oneshot(get("/api/metrics/endpoints", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_text(response).await.is_empty());
}

#[tokio::test]
async fn scrape_marks_monitor_truncated_when_latest_observation_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.metrics_scrape_token_hash = scrape_token_hash();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let monitor = crate::uptime_monitor::ServiceMonitor {
        monitor_id: "monitor-a".to_string(),
        name: "monitor-a".to_string(),
        target: crate::uptime_monitor::MonitorTarget::Ping {
            host: xp_test_fixtures::primary_host().to_string(),
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy::default(),
        lifecycle: crate::uptime_monitor::MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 0,
    };
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::CreateServiceMonitor { monitor }
            .apply(store.state_mut())
            .unwrap();
    }
    let now = chrono::Utc::now().timestamp().max(0);
    let connection = rusqlite::Connection::open(tmp.path().join("uptime.sqlite3")).unwrap();
    connection
        .execute(
            "INSERT INTO uptime_observations
             (id, monitor_id, revision, observer_node_id, slot_unix_seconds,
              observed_at_unix_seconds, ad_hoc, enqueued, payload)
             VALUES (?1, ?2, 1, ?3, ?4, ?4, 0, 0, ?5)",
            rusqlite::params![
                "bad-observation",
                "monitor-a",
                xp_test_fixtures::identifier_ulid_d(),
                now,
                b"not-json",
            ],
        )
        .unwrap();
    let response = app
        .oneshot(get("/api/metrics/monitors", Some(SCRAPE_TOKEN), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_text(response).await;
    assert!(
        body.contains("xp_service_monitor_capture_gap_truncated{monitor_id=\"monitor-a\"} 1"),
        "{body}"
    );
}
