use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;
use wiremock::MockServer;

use super::prometheus_history::{
    empty_matrix, fixed_points, matrix, mount_responder, query_i64, query_text,
};
use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

#[tokio::test]
async fn endpoint_probe_history_includes_current_hour_and_deduplicates_node() {
    let mock = MockServer::start().await;
    mount_responder(&mock, move |request| {
        let query = query_text(request);
        let node = xp_test_fixtures::primary_node_id();
        let start = query_i64(request, "start");
        let checked_at = start + 60;
        if query.contains("xp_endpoint_probe_checked_timestamp_seconds") {
            matrix(
                json!({"node": node}),
                fixed_points(&[
                    (start, &checked_at.to_string()),
                    (start + 60, &checked_at.to_string()),
                ]),
            )
        } else if query.contains("xp_endpoint_probe_success") {
            matrix(
                json!({"node": node}),
                fixed_points(&[(start, "1"), (start + 60, "1")]),
            )
        } else if query.contains("xp_endpoint_probe_skipped") {
            matrix(
                json!({"node": node}),
                fixed_points(&[(start, "0"), (start + 60, "0")]),
            )
        } else if query.contains("xp_endpoint_probe_latency_ms") {
            matrix(
                json!({"node": node}),
                fixed_points(&[(start, "5"), (start + 60, "5")]),
            )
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
    }
    let uri = format!("/api/admin/endpoints/{endpoint_id}/probe-history?hours=2");
    let request_started = chrono::Utc::now().timestamp();
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let slot = body["slots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|slot| slot["sample_count"] == 1)
        .expect("one slot has the deduplicated sample");
    assert_eq!(slot["by_node"].as_array().unwrap().len(), 1);
    assert_eq!(slot["by_node"][0]["ok"], true, "body: {body}");
    assert_eq!(slot["by_node"][0]["skipped"], false, "body: {body}");
    assert_eq!(slot["by_node"][0]["latency_ms"], 5, "body: {body}");
    assert!(
        mock.received_requests()
            .await
            .unwrap()
            .iter()
            .any(|request| query_i64(request, "end") >= request_started)
    );
}
