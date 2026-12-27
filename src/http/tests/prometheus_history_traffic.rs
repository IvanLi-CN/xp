use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;
use wiremock::MockServer;

use super::prometheus_history::{
    empty_matrix, matrix, mount_responder, query_i64, query_text, range_points,
};
use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

async fn mount_traffic_mock(mock: &MockServer, empty_current_day: bool, with_cycle: bool) {
    mount_traffic_mock_with(
        mock,
        empty_current_day,
        with_cycle,
        "monthly",
        "active",
        "0",
    )
    .await;
}

async fn mount_traffic_mock_with(
    mock: &MockServer,
    empty_current_day: bool,
    with_cycle: bool,
    cycle_mode: &'static str,
    sampling_state: &'static str,
    overflow: &'static str,
) {
    mount_responder(mock, move |request| {
        let query = query_text(request);
        let start = query_i64(request, "start");
        let end = query_i64(request, "end");
        let timestamp_query = query.starts_with("timestamp(");
        if query.contains("xp_metrics_replay_overflow") {
            matrix(json!({}), vec![(start, overflow.to_string())])
        } else if query.contains("xp_traffic_uplink_bytes_delta") {
            if empty_current_day && start == end {
                empty_matrix()
            } else {
                matrix(json!({}), range_points(request, "120"))
            }
        } else if query.contains("xp_traffic_downlink_bytes_delta") {
            if empty_current_day && start == end {
                empty_matrix()
            } else {
                matrix(json!({}), range_points(request, "240"))
            }
        } else if query.contains("xp_traffic_bucket_complete") {
            if empty_current_day && start == end {
                empty_matrix()
            } else {
                let value = if query.starts_with("count_over_time") {
                    "288"
                } else {
                    "1"
                };
                matrix(json!({}), range_points(request, value))
            }
        } else if query.contains("xp_traffic_source_state") {
            let labels = if timestamp_query {
                json!({"state": sampling_state, "source": "xray"})
            } else {
                json!({
                    "__name__": "xp_traffic_source_state",
                    "state": sampling_state,
                    "source": "xray"
                })
            };
            matrix(labels, vec![(start, "1".to_string())])
        } else if !with_cycle && query.contains("xp_traffic_cycle_") {
            empty_matrix()
        } else if query.contains("xp_traffic_cycle_uplink_bytes_total") {
            let labels = if timestamp_query {
                json!({"mode": cycle_mode})
            } else {
                json!({"__name__": "xp_traffic_cycle_uplink_bytes_total", "mode": cycle_mode})
            };
            matrix(labels, vec![(start, "1000".to_string())])
        } else if query.contains("xp_traffic_cycle_downlink_bytes_total") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_downlink_bytes_total", "mode": cycle_mode}),
                vec![(start, "2000".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_complete") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_complete", "mode": cycle_mode}),
                vec![(start, "1".to_string())],
            )
        } else if query.contains("xp_traffic_last_sample_timestamp_seconds") {
            matrix(json!({}), vec![(start, end.to_string())])
        } else if query.contains("xp_traffic_cycle_start_timestamp_seconds") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_start_timestamp_seconds", "mode": cycle_mode}),
                vec![(start, "1767225600".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_end_timestamp_seconds") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_end_timestamp_seconds", "mode": cycle_mode}),
                vec![(start, "1769904000".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_tracking_since_timestamp_seconds") {
            matrix(
                json!({
                    "__name__": "xp_traffic_cycle_tracking_since_timestamp_seconds",
                    "mode": cycle_mode
                }),
                vec![(start, "1767225600".to_string())],
            )
        } else {
            empty_matrix()
        }
    })
    .await;
}

#[tokio::test]
async fn node_traffic_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    mount_traffic_mock(&mock, false, true).await;

    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=31d");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["traffic"]["summary"]["mode"], "cycle");
    assert_eq!(body["traffic"]["summary"]["uplink_bytes"], 1000);
    assert_eq!(body["traffic"]["summary"]["downlink_bytes"], 2000);
    assert_eq!(body["traffic"]["summary"]["complete"], true);
    assert_eq!(body["traffic"]["partial"], false);
    assert!(
        body["traffic"]["current"]
            .as_array()
            .is_some_and(|points| !points.is_empty()),
        "body: {body}"
    );
    let requests = mock.received_requests().await.unwrap();
    let queries = requests.iter().map(query_text).collect::<Vec<_>>();
    assert!(
        queries
            .iter()
            .any(|query| { query.contains("sum_over_time(xp_traffic_uplink_bytes_delta") })
    );
    assert!(
        queries
            .iter()
            .any(|query| query.contains("xp_traffic_cycle_start_timestamp_seconds"))
    );
}

#[tokio::test]
async fn node_traffic_24h_uses_closed_buckets_and_reference() {
    let mock = MockServer::start().await;
    mount_traffic_mock(&mock, false, false).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["traffic"]["summary"]["mode"], "rolling_30d");
    assert_eq!(body["traffic"]["partial"], false, "body: {body}");
    assert_eq!(body["traffic"]["current"].as_array().unwrap().len(), 288);
    assert_eq!(body["traffic"]["reference"].as_array().unwrap().len(), 288);
    let window_end = body["traffic"]["window_end_at"]
        .as_str()
        .unwrap()
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap()
        .timestamp();
    assert_eq!(window_end.rem_euclid(300), 0);
    let queries = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(query_text)
        .collect::<Vec<_>>();
    assert!(
        queries
            .iter()
            .any(|query| { query.contains("last_over_time(xp_traffic_uplink_bytes_delta") })
    );
}

#[tokio::test]
async fn node_traffic_daily_marks_missing_buckets_partial() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let step = query_i64(request, "step");
        if query.contains("xp_traffic_uplink_bytes_delta") {
            matrix(json!({}), range_points(request, "120"))
        } else if query.contains("xp_traffic_downlink_bytes_delta") {
            matrix(json!({}), range_points(request, "240"))
        } else if query.contains("xp_traffic_bucket_complete") {
            let value = if query.starts_with("count_over_time") {
                if step == 86_400 || !query.contains("offset 1s") {
                    "287"
                } else {
                    "1"
                }
            } else {
                "1"
            };
            matrix(json!({}), range_points(request, value))
        } else if query.contains("xp_traffic_source_state") {
            matrix(
                json!({"state": "active", "source": "xray"}),
                vec![(query_i64(request, "start"), "1".to_string())],
            )
        } else if query.contains("xp_traffic_last_sample_timestamp_seconds") {
            matrix(
                json!({}),
                vec![(
                    query_i64(request, "start"),
                    query_i64(request, "start").to_string(),
                )],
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
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=31d");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["traffic"]["partial"], true, "body: {body}");
    assert!(
        body["traffic"]["current"]
            .as_array()
            .unwrap()
            .iter()
            .any(|point| point["complete"] == false),
        "body: {body}"
    );
    assert_eq!(body["traffic"]["summary"]["complete"], false);
}

#[tokio::test]
async fn traffic_current_day_without_closed_buckets_is_not_partial() {
    let mock = MockServer::start().await;
    mount_traffic_mock(&mock, true, false).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
        .unwrap()
        .unwrap();
    let day_start = 1_765_000_000_i64.div_euclid(86_400) * 86_400;
    let now = day_start + 60;
    let report = crate::http::prometheus_history::traffic_report_at(
        &client,
        "cluster-a",
        xp_test_fixtures::primary_node_id(),
        crate::node_history::TrafficWindow::Days31,
        now,
    )
    .await
    .unwrap();
    assert!(!report.partial);
    assert!(report.summary.complete);
    assert!(
        !report
            .warnings
            .iter()
            .any(|warning| warning.contains("sampling gap in current window"))
    );
    let today = report.current.last().expect("current day point");
    assert!(today.is_current_day);
    assert!(today.complete);
    assert!(today.uplink_bytes.is_none());
}

#[tokio::test]
async fn traffic_internal_lookbacks_clamp_to_configured_window() {
    let mock = MockServer::start().await;
    mount_traffic_mock(&mock, false, false).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    config.prometheus_query_max_window_days = 1;
    let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
        .unwrap()
        .unwrap();
    let day_start = 1_765_000_000_i64.div_euclid(86_400) * 86_400;
    let report = crate::http::prometheus_history::traffic_report_at(
        &client,
        "cluster-a",
        xp_test_fixtures::primary_node_id(),
        crate::node_history::TrafficWindow::Days31,
        day_start + 60,
    )
    .await
    .unwrap();
    assert!(report.partial);
    let max_window = 86_400;
    for request in mock.received_requests().await.unwrap() {
        let start = query_i64(&request, "start");
        let end = query_i64(&request, "end");
        assert!(
            end.saturating_sub(start) <= max_window,
            "{} span {} exceeds {max_window}",
            query_text(&request),
            end.saturating_sub(start)
        );
    }
}

#[tokio::test]
async fn traffic_unlimited_cycle_mode_uses_rolling_summary() {
    let mock = MockServer::start().await;
    mount_traffic_mock_with(&mock, false, true, "unlimited", "active", "0").await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(
        body["traffic"]["summary"]["mode"], "rolling_30d",
        "body: {body}"
    );
}

#[tokio::test]
async fn traffic_degraded_sampling_is_reported() {
    let mock = MockServer::start().await;
    mount_traffic_mock_with(&mock, false, false, "monthly", "unavailable", "0").await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(
        body["traffic"]["sampling"]["state"], "unavailable",
        "body: {body}"
    );
    assert_eq!(body["traffic"]["partial"], true, "body: {body}");
    assert!(
        body["traffic"]["warnings"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| {
                item.as_str()
                    .is_some_and(|warning| warning.contains("traffic sampling unavailable"))
            })),
        "body: {body}"
    );
}

#[tokio::test]
async fn traffic_replay_overflow_marks_summary_and_points_incomplete() {
    let mock = MockServer::start().await;
    mount_traffic_mock_with(&mock, false, true, "monthly", "active", "1").await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["traffic"]["partial"], true, "body: {body}");
    assert_eq!(
        body["traffic"]["summary"]["complete"], false,
        "body: {body}"
    );
    assert!(
        body["traffic"]["current"]
            .as_array()
            .is_some_and(|points| points.iter().all(|point| point["complete"] == false)),
        "body: {body}"
    );
    assert!(
        body["traffic"]["reference"]
            .as_array()
            .is_some_and(|points| points.iter().all(|point| point["complete"] == false)),
        "body: {body}"
    );
    let requests = mock.received_requests().await.unwrap();
    let overflow = requests
        .iter()
        .find(|request| query_text(request).contains("xp_metrics_replay_overflow"))
        .expect("overflow query");
    assert!(
        query_text(overflow).contains("[86400s]"),
        "{}",
        query_text(overflow)
    );
    assert_eq!(query_i64(overflow, "start"), query_i64(overflow, "end"));
}
