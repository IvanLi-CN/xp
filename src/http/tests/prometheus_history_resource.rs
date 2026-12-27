use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;
use wiremock::MockServer;

use super::prometheus_history::{
    empty_matrix, matrix, mount_responder, query_i64, query_text, range_points,
};
use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

#[tokio::test]
async fn resource_history_reports_scrape_gap_with_observed_sample() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        if query.contains("xp_resource_minute") {
            matrix(json!({}), range_points(request, "10"))
        } else if query.contains("xp_resource_samples_") {
            matrix(json!({}), range_points(request, "4"))
        } else if query.contains("xp_resource_metric_capability") {
            matrix(
                json!({"capability": "supported"}),
                range_points(request, "1"),
            )
        } else if query.contains("up{") {
            matrix(json!({}), range_points(request, "0"))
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
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?",
            "metric=cpu_busy_percent&from=1765000020&to=1765000140&resolution=1m"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["quality"], "partial", "body: {body}");
    assert_eq!(body["points"].as_array().unwrap().len(), 2, "body: {body}");
    assert!(
        body["points"]
            .as_array()
            .unwrap()
            .iter()
            .all(|point| point["value"] == 10.0),
        "body: {body}"
    );
    assert!(
        body["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["reason_code"] == "prometheus_scrape_gap")
    );
}

#[tokio::test]
async fn resource_history_live_window_skips_just_closed_bucket() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        if query.contains("xp_metrics_replay_overflow") {
            matrix(
                json!({}),
                vec![(query_i64(request, "start"), "0".to_string())],
            )
        } else {
            matrix(json!({}), range_points(request, "1"))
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
    let to = chrono::Utc::now().timestamp();
    let from = to - 3600;
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?",
            "metric=cpu_busy_percent&from={from}&to={to}&resolution=1m&limit=10"
        ),
        node_id = node_id,
        from = from,
        to = to
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    for request in mock.received_requests().await.unwrap() {
        let end = query_i64(&request, "end");
        assert!(
            end <= to - 60,
            "{} end {end} must skip the just-closed bucket at {to}",
            query_text(&request)
        );
    }
}

#[tokio::test]
async fn resource_history_rejects_fine_resolution_over_point_budget() {
    let mock = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let to = chrono::Utc::now().timestamp();
    let from = to - 90 * 86_400;
    for resolution in ["1m", "15m", "1h"] {
        let uri = format!(
            concat!(
                "/api/admin/nodes/{node_id}/resources/history?",
                "metric=cpu_busy_percent&from={from}&to={to}&resolution={resolution}&limit=1500"
            ),
            node_id = node_id,
            from = from,
            to = to,
            resolution = resolution
        );
        let response = app.clone().oneshot(req_authed("GET", &uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{resolution}");
    }
    assert!(mock.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn resource_history_rejects_timestamp_alignment_overflow() {
    let mock = MockServer::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?",
            "metric=cpu_busy_percent&from=9223372036854775801&",
            "to=9223372036854775807&resolution=1m"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(mock.received_requests().await.unwrap().is_empty());
}
