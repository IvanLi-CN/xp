use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::prometheus_history::{empty_matrix, mount_responder, query_i64, query_text};
use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

fn series(node: &str, points: Vec<(i64, String)>) -> serde_json::Value {
    json!({"metric": {"node": node}, "values": points})
}

#[tokio::test]
async fn endpoint_probe_history_includes_current_hour_and_deduplicates_node() {
    let mock = MockServer::start().await;
    mount_responder(&mock, move |request| {
        let query = query_text(request);
        let start = query_i64(request, "start");
        let end = query_i64(request, "end");
        let current_hour = (end - 1).div_euclid(3_600) * 3_600;
        let previous_hour = current_hour - 3_600;
        let node_a = xp_test_fixtures::primary_node_id();
        let node_b = xp_test_fixtures::secondary_node_id();
        let checked_a = vec![
            (start, (current_hour + 120).to_string()),
            (start + 60, (current_hour + 60).to_string()),
            (start + 120, (previous_hour + 120).to_string()),
        ];
        let checked_b = vec![(start, (current_hour + 90).to_string())];
        let node_a_evaluations = vec![
            (start, "1".to_string()),
            (start + 60, "0".to_string()),
            (start + 120, "1".to_string()),
        ];
        let node_b_evaluations = vec![
            (start, "1".to_string()),
            (start + 60, "1".to_string()),
            (start + 120, "1".to_string()),
        ];
        if query.contains("xp_endpoint_probe_checked_timestamp_seconds") {
            json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [
                    series(node_a, checked_a),
                    series(node_b, checked_b),
                ]}
            })
        } else if query.contains("xp_endpoint_probe_success") {
            json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [
                    series(node_a, node_a_evaluations),
                    series(node_b, node_b_evaluations),
                ]}
            })
        } else if query.contains("xp_endpoint_probe_skipped") {
            let zeros = vec![
                (start, "0".to_string()),
                (start + 60, "0".to_string()),
                (start + 120, "0".to_string()),
            ];
            json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [
                    series(node_a, zeros.clone()),
                    series(node_b, zeros),
                ]}
            })
        } else if query.contains("xp_endpoint_probe_latency_ms") {
            json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [
                    series(node_a, vec![
                        (start, "5".to_string()),
                        (start + 60, "9".to_string()),
                        (start + 120, "5".to_string()),
                    ]),
                    series(node_b, vec![(start, "7".to_string())]),
                ]}
            })
        } else {
            empty_matrix()
        }
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let endpoint_id = xp_test_fixtures::primary_endpoint_id().to_string();
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                node_id,
                tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8388,
                meta: json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let now = chrono::Utc::now();
        for offset in [-2_i64, -1, 0, 1] {
            let key = crate::endpoint_probe::format_hour_key(now + chrono::Duration::hours(offset));
            store
                .state_mut()
                .endpoint_probe_participants_by_hour
                .insert(
                    key,
                    std::collections::BTreeSet::from([
                        xp_test_fixtures::primary_node_id().to_string(),
                        xp_test_fixtures::secondary_node_id().to_string(),
                    ]),
                );
        }
    }
    let uri = format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=2");
    let request_started = chrono::Utc::now().timestamp();
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let slots = body["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 2);
    let end = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| query_i64(request, "end"))
        .max()
        .unwrap();
    let current_hour = (end - 1).div_euclid(3_600) * 3_600;
    let current_slot = slots
        .iter()
        .find(|slot| {
            slot["hour"]
                == crate::endpoint_probe::format_hour_key(
                    chrono::DateTime::<chrono::Utc>::from_timestamp(current_hour, 0).unwrap(),
                )
        })
        .expect("current hour slot is present");
    assert_eq!(current_slot["sample_count"], 2, "body: {body}");
    let by_node = current_slot["by_node"].as_array().unwrap();
    assert_eq!(by_node.len(), 2, "body: {body}");
    let node_a = by_node
        .iter()
        .find(|item| item["node_id"] == xp_test_fixtures::primary_node_id())
        .expect("node a sample");
    assert_eq!(node_a["ok"], true, "body: {body}");
    assert_eq!(node_a["skipped"], false, "body: {body}");
    assert_eq!(node_a["latency_ms"], 5, "body: {body}");
    assert_eq!(
        node_a["checked_at"],
        chrono::DateTime::<chrono::Utc>::from_timestamp(current_hour + 120, 0)
            .unwrap()
            .to_rfc3339(),
        "body: {body}"
    );
    let node_b = by_node
        .iter()
        .find(|item| item["node_id"] == xp_test_fixtures::secondary_node_id())
        .expect("node b sample");
    assert_eq!(node_b["latency_ms"], 7, "body: {body}");
    assert!(end >= request_started);
}

#[tokio::test]
async fn endpoint_probe_history_filters_nodes_no_longer_participating() {
    let mock = MockServer::start().await;
    mount_responder(&mock, move |request| {
        let query = query_text(request);
        let start = query_i64(request, "start");
        let end = query_i64(request, "end");
        let current_hour = (end - 1).div_euclid(3_600) * 3_600;
        let node_a = xp_test_fixtures::primary_node_id();
        let node_b = xp_test_fixtures::secondary_node_id();
        let value = if query.contains("xp_endpoint_probe_checked_timestamp_seconds") {
            (current_hour + 60).to_string()
        } else if query.contains("xp_endpoint_probe_success") {
            "1".to_string()
        } else if query.contains("xp_endpoint_probe_skipped") {
            "0".to_string()
        } else if query.contains("xp_endpoint_probe_latency_ms") {
            "5".to_string()
        } else {
            return empty_matrix();
        };
        json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": [
                series(node_a, vec![(start, value.clone())]),
                series(node_b, vec![(start, value)]),
            ]}
        })
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let endpoint_id = xp_test_fixtures::primary_endpoint_id().to_string();
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
                tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8388,
                meta: json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let now = chrono::Utc::now();
        for offset in [-1_i64, 0, 1] {
            let key = crate::endpoint_probe::format_hour_key(now + chrono::Duration::hours(offset));
            store
                .state_mut()
                .endpoint_probe_participants_by_hour
                .insert(
                    key,
                    std::collections::BTreeSet::from([
                        xp_test_fixtures::primary_node_id().to_string()
                    ]),
                );
        }
    }
    let uri = format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=1");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let slot = &body["slots"][0];
    assert_eq!(slot["participating_nodes"], 1, "body: {body}");
    assert_eq!(slot["sample_count"], 1, "body: {body}");
    assert_eq!(
        slot["by_node"][0]["node_id"],
        xp_test_fixtures::primary_node_id()
    );
}

#[tokio::test]
async fn endpoint_probe_history_rechecks_endpoint_after_prometheus_wait() {
    struct DelayedResponder;
    impl Respond for DelayedResponder {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(150))
                .set_body_json(json!({
                    "status": "success",
                    "data": {"resultType": "matrix", "result": []}
                }))
        }
    }
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(DelayedResponder)
        .mount(&mock)
        .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let endpoint_id = xp_test_fixtures::primary_endpoint_id().to_string();
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                node_id,
                tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8388,
                meta: json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let uri = format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=1");
    let request = tokio::spawn({
        let app = app.clone();
        async move { app.oneshot(req_authed("GET", &uri)).await.unwrap() }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if !mock.received_requests().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("request reached Prometheus before endpoint deletion");
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::DeleteEndpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let response = request.await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn endpoint_probe_history_ignores_stale_latency_for_failed_and_skipped_samples() {
    let mock = MockServer::start().await;
    mount_responder(&mock, move |request| {
        let query = query_text(request);
        let start = query_i64(request, "start");
        let end = query_i64(request, "end");
        let current_hour = (end - 1).div_euclid(3_600) * 3_600;
        let node_a = xp_test_fixtures::primary_node_id();
        let node_b = xp_test_fixtures::secondary_node_id();
        let (value_a, value_b) = if query.contains("xp_endpoint_probe_checked_timestamp_seconds") {
            let value = (current_hour + 60).to_string();
            (value.clone(), value)
        } else if query.contains("xp_endpoint_probe_success")
            || query.contains("xp_endpoint_probe_skipped")
        {
            ("0".to_string(), "1".to_string())
        } else if query.contains("xp_endpoint_probe_latency_ms") {
            ("25".to_string(), "25".to_string())
        } else {
            return empty_matrix();
        };
        json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": [
                series(node_a, vec![(start, value_a)]),
                series(node_b, vec![(start, value_b)]),
            ]}
        })
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let endpoint_id = xp_test_fixtures::primary_endpoint_id().to_string();
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
                tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8388,
                meta: json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let now = chrono::Utc::now();
        for offset in [-1_i64, 0, 1] {
            let key = crate::endpoint_probe::format_hour_key(now + chrono::Duration::hours(offset));
            store
                .state_mut()
                .endpoint_probe_participants_by_hour
                .insert(
                    key,
                    std::collections::BTreeSet::from([
                        xp_test_fixtures::primary_node_id().to_string(),
                        xp_test_fixtures::secondary_node_id().to_string(),
                    ]),
                );
        }
    }
    let uri = format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=1");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let by_node = body["slots"][0]["by_node"].as_array().unwrap();
    for node_id in [
        xp_test_fixtures::primary_node_id(),
        xp_test_fixtures::secondary_node_id(),
    ] {
        let sample = by_node
            .iter()
            .find(|item| item["node_id"] == node_id)
            .expect("node sample");
        assert!(sample["latency_ms"].is_null(), "body: {body}");
    }
}
