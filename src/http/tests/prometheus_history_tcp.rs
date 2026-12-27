use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;
use wiremock::MockServer;

use super::prometheus_history::{
    empty_matrix, matrix, mount_responder, query_i64, query_text, range_points,
};
use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

#[tokio::test]
async fn tcp_connections_history_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let start = query_i64(request, "start");
        let class = query.contains("xp_tcp_connections_class");
        let labels = if class {
            json!({"class": "inbound"})
        } else {
            json!({})
        };
        let value = if query.contains("xp_tcp_connections_truncated")
            || query.contains("xp_tcp_connections_partial")
        {
            "0"
        } else if query.starts_with("min_over_time") {
            if class { "2" } else { "5" }
        } else if query.starts_with("avg_over_time") {
            if class { "2.5" } else { "5.5" }
        } else if query.starts_with("max_over_time") {
            if class { "3" } else { "6" }
        } else if query.starts_with("count_over_time") {
            "1"
        } else {
            "0"
        };
        matrix(labels, vec![(start, value.to_string())])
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
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h");
    let response = app.clone().oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(
        body["total"]["points"]
            .as_array()
            .is_some_and(|points| !points.is_empty()),
        "body: {body}"
    );
    assert!(
        body["classes"]
            .as_array()
            .is_some_and(|classes| classes.iter().any(|class| class["class"] == "inbound")),
        "body: {body}"
    );

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 10);
    let queries = requests.iter().map(query_text).collect::<Vec<_>>();
    assert!(
        queries
            .iter()
            .any(|query| query.contains("xp_tcp_connections{"))
    );
    assert!(
        queries
            .iter()
            .any(|query| query.contains("xp_tcp_connections_class{"))
    );
    assert!(!queries.iter().any(|query| query.contains("_total")));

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
        crate::state::DesiredStateCommand::DeleteEndpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert!(
        body["deleted_subjects"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["subject"] == endpoint_id)),
        "body: {body}"
    );
    assert_eq!(body["subjects_omitted"], false, "body: {body}");
    assert!(
        body["reasons"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "endpoint_deleted")),
        "body: {body}"
    );
}

#[tokio::test]
async fn tcp_connections_history_excludes_open_bucket_and_propagates_class_quality() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let class = query.contains("xp_tcp_connections_class");
        let labels = if class {
            json!({"class": "inbound"})
        } else {
            json!({})
        };
        let value = if query.contains("xp_tcp_connections_truncated")
            || query.contains("xp_tcp_connections_partial")
        {
            "0"
        } else if query.starts_with("count_over_time") {
            "5"
        } else if query.starts_with("min_over_time") {
            if class { "2" } else { "5" }
        } else if query.starts_with("avg_over_time") {
            if class { "2.5" } else { "5.5" }
        } else if query.starts_with("max_over_time") {
            if class { "3" } else { "6" }
        } else {
            "0"
        };
        matrix(labels, range_points(request, value))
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
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&resolution=5m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["quality"], "complete", "body: {body}");
    let window_end = body["window_end"]
        .as_str()
        .unwrap()
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap()
        .timestamp();
    assert!(window_end <= chrono::Utc::now().timestamp() - 300);
    let class_point = &body["classes"][0]["points"][0];
    assert_eq!(class_point["partial"], false, "body: {body}");
    assert_eq!(class_point["truncated"], false, "body: {body}");
}

#[tokio::test]
async fn tcp_connections_history_propagates_total_truncation_to_classes() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let class = query.contains("xp_tcp_connections_class");
        let labels = if class {
            json!({"class": "inbound"})
        } else {
            json!({})
        };
        let value = if query.contains("xp_tcp_connections_truncated") {
            "1"
        } else if query.contains("xp_tcp_connections_partial") {
            "0"
        } else if query.starts_with("count_over_time") {
            "5"
        } else if query.starts_with("min_over_time") {
            if class { "2" } else { "5" }
        } else if query.starts_with("avg_over_time") {
            if class { "2.5" } else { "5.5" }
        } else if query.starts_with("max_over_time") {
            if class { "3" } else { "6" }
        } else {
            "0"
        };
        matrix(labels, range_points(request, value))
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
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&resolution=5m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["quality"], "partial", "body: {body}");
    assert_eq!(
        body["classes"][0]["points"][0]["truncated"], true,
        "body: {body}"
    );
}

#[tokio::test]
async fn tcp_connections_history_reports_leading_missing_buckets() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let end = query_i64(request, "end");
        let class = query.contains("xp_tcp_connections_class");
        let labels = if class {
            json!({"class": "inbound"})
        } else {
            json!({})
        };
        let value = if query.contains("xp_tcp_connections_truncated")
            || query.contains("xp_tcp_connections_partial")
        {
            "0"
        } else if query.starts_with("count_over_time") {
            "5"
        } else if query.starts_with("min_over_time") {
            if class { "2" } else { "5" }
        } else if query.starts_with("avg_over_time") {
            if class { "2.5" } else { "5.5" }
        } else if query.starts_with("max_over_time") {
            if class { "3" } else { "6" }
        } else {
            "0"
        };
        matrix(labels, vec![(end, value.to_string())])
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
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&resolution=1m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["quality"], "partial", "body: {body}");
    assert!(
        body["gaps"]
            .as_array()
            .is_some_and(|gaps| gaps.iter().any(|gap| gap["reason"] == "missing_samples")),
        "body: {body}"
    );
    assert!(
        body["reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|reason| reason == "missing_samples")),
        "body: {body}"
    );
}

#[tokio::test]
async fn tcp_connections_history_keeps_per_endpoint_minutes_inside_last_closed_bucket() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |_| empty_matrix()).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = xp_test_fixtures::identifier_ulid_d().to_string();
    let endpoint_id = xp_test_fixtures::primary_endpoint_id().to_string();
    let bucket_start = chrono::Utc::now()
        .timestamp()
        .saturating_sub(900)
        .div_euclid(300)
        * 300;
    let inside_minute = bucket_start + 60;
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
        store
            .record_tcp_connection_usage_samples(
                chrono::DateTime::from_timestamp(inside_minute, 0).unwrap(),
                true,
                None,
                &[crate::tcp_connection_usage::TcpConnectionMinuteSample {
                    node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
                    endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
                    endpoint_tag: xp_test_fixtures::primary_endpoint_tag().to_string(),
                    port: 8388,
                    count: 2,
                }],
            )
            .unwrap();
    }
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&resolution=5m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    let series = body["per_endpoint_series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["endpoint_id"] == endpoint_id)
        .expect("endpoint series");
    assert!(
        series["series"]
            .as_array()
            .is_some_and(|points| points.iter().any(|point| {
                point["minute"]
                    .as_str()
                    .and_then(|minute| chrono::DateTime::parse_from_rfc3339(minute).ok())
                    .is_some_and(|minute| minute.timestamp() == inside_minute)
            })),
        "body: {body}"
    );
}

#[tokio::test]
async fn tcp_connections_history_clamps_to_configured_max_window() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |_| empty_matrix()).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    config.prometheus_query_max_window_days = 1;
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=7d&resolution=5m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert!(
        body["reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|reason| reason == "window_truncated")),
        "body: {body}"
    );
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
async fn tcp_connections_history_clips_legacy_subjects_and_hides_deleted_endpoints() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |_| empty_matrix()).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = xp_test_fixtures::identifier_ulid_d().to_string();
    let closed = chrono::Utc::now().timestamp().div_euclid(60) * 60 - 120;
    let open = closed + 60;
    let primary = xp_test_fixtures::primary_endpoint_id().to_string();
    let secondary = xp_test_fixtures::secondary_endpoint_id().to_string();
    {
        let mut history =
            crate::tcp_connection_history::TcpConnectionHistoryStore::open(tmp.path()).unwrap();
        let mut closed_counts = std::collections::BTreeMap::new();
        closed_counts.insert(
            (
                crate::tcp_connection_history::ConnectionClass::Inbound,
                primary.clone(),
            ),
            3,
        );
        closed_counts.insert(
            (
                crate::tcp_connection_history::ConnectionClass::Inbound,
                secondary.clone(),
            ),
            2,
        );
        history
            .record_minute(
                &node_id,
                chrono::DateTime::from_timestamp(closed, 0).unwrap(),
                &crate::tcp_connection_history::FullSiteMinuteSample::new(
                    closed_counts,
                    false,
                    false,
                    vec![crate::tcp_connection_history::ConnectionClass::Inbound],
                ),
            )
            .unwrap();
        let mut open_counts = std::collections::BTreeMap::new();
        open_counts.insert(
            (
                crate::tcp_connection_history::ConnectionClass::Inbound,
                secondary.clone(),
            ),
            1,
        );
        history
            .record_minute(
                &node_id,
                chrono::DateTime::from_timestamp(open, 0).unwrap(),
                &crate::tcp_connection_history::FullSiteMinuteSample::new(
                    open_counts,
                    false,
                    false,
                    vec![crate::tcp_connection_history::ConnectionClass::Inbound],
                ),
            )
            .unwrap();
    }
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
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: crate::domain::Endpoint {
                endpoint_id: xp_test_fixtures::secondary_endpoint_id().to_string(),
                node_id: xp_test_fixtures::identifier_ulid_d().to_string(),
                tag: xp_test_fixtures::secondary_endpoint_tag().to_string(),
                kind: crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 8389,
                meta: json!({}),
            },
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        crate::state::DesiredStateCommand::DeleteEndpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&resolution=1m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert!(
        body["deleted_subjects"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["subject"] == primary)),
        "body: {body}"
    );
    assert!(
        body["subjects"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item["subject"] != primary)),
        "body: {body}"
    );
    let secondary_series = body["subjects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["subject"] == secondary)
        .expect("secondary subject remains visible");
    let points = secondary_series["points"].as_array().unwrap();
    assert!(!points.is_empty(), "body: {body}");
    let window_end = chrono::DateTime::parse_from_rfc3339(body["window_end"].as_str().unwrap())
        .unwrap()
        .with_timezone(&chrono::Utc);
    for point in points {
        let bucket = chrono::DateTime::parse_from_rfc3339(point["bucket_start"].as_str().unwrap())
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(
            bucket <= window_end,
            "point outside Prometheus window: {point}"
        );
    }
    assert!(
        body["reasons"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "empty_window")),
        "body: {body}"
    );
}

#[tokio::test]
async fn tcp_connections_history_daily_empty_window_has_ordered_bounds() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |_| empty_matrix()).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&resolution=daily");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let window_start = chrono::DateTime::parse_from_rfc3339(body["window_start"].as_str().unwrap())
        .unwrap()
        .with_timezone(&chrono::Utc);
    let window_end = chrono::DateTime::parse_from_rfc3339(body["window_end"].as_str().unwrap())
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert!(window_start <= window_end, "body: {body}");
    assert!(
        body["reasons"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "empty_window")),
        "body: {body}"
    );
}

#[tokio::test]
async fn tcp_connections_history_chunks_seven_day_five_minute_window() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let class = query.contains("xp_tcp_connections_class");
        let labels = if class {
            json!({"class": "inbound"})
        } else {
            json!({})
        };
        let value = if query.contains("xp_tcp_connections_truncated")
            || query.contains("xp_tcp_connections_partial")
        {
            "0"
        } else if query.starts_with("count_over_time") {
            "5"
        } else if query.starts_with("min_over_time") {
            if class { "2" } else { "5" }
        } else if query.starts_with("avg_over_time") {
            if class { "2.5" } else { "5.5" }
        } else if query.starts_with("max_over_time") {
            if class { "3" } else { "6" }
        } else {
            "0"
        };
        matrix(labels, range_points(request, value))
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
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=7d&resolution=5m");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["quality"], "complete", "body: {body}");
    assert_eq!(body["truncated"], false, "body: {body}");
    assert!(
        !body["reasons"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "window_truncated")),
        "body: {body}"
    );
    let requests = mock.received_requests().await.unwrap();
    assert!(
        requests.len() > 10,
        "7-day five-minute queries must be chunked: {}",
        requests.len()
    );
}

#[tokio::test]
async fn tcp_connections_history_remote_short_window_degrades_when_target_unreachable() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        let class = query.contains("xp_tcp_connections_class");
        let labels = if class {
            json!({"class": "inbound"})
        } else {
            json!({})
        };
        let value = if query.contains("xp_tcp_connections_truncated")
            || query.contains("xp_tcp_connections_partial")
        {
            "0"
        } else if query.starts_with("count_over_time") {
            "5"
        } else if query.starts_with("min_over_time") {
            if class { "2" } else { "5" }
        } else if query.starts_with("avg_over_time") {
            if class { "2.5" } else { "5.5" }
        } else if query.starts_with("max_over_time") {
            if class { "3" } else { "6" }
        } else {
            "0"
        };
        matrix(labels, range_points(request, value))
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let remote_id = xp_test_fixtures::secondary_node_id().to_string();
    {
        let mut store = store.lock().await;
        store.state_mut().nodes.insert(
            remote_id.clone(),
            crate::domain::Node {
                node_id: xp_test_fixtures::secondary_node_id().to_string(),
                node_name: xp_test_fixtures::secondary_node_name().to_string(),
                access_host: xp_test_fixtures::secondary_host().to_string(),
                api_base_url: xp_test_fixtures::url_loopback1().to_string(),
                quota_limit_bytes: 0,
                quota_reset: crate::domain::NodeQuotaReset::default(),
            },
        );
    }
    let uri = format!("/api/admin/nodes/{remote_id}/tcp-connections?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert!(
        body["total"]["points"]
            .as_array()
            .is_some_and(|points| !points.is_empty()),
        "body: {body}"
    );
    assert_eq!(body["subjects_omitted"], true, "body: {body}");
    assert_eq!(body["quality"], "partial", "body: {body}");
    assert!(
        body["reasons"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "target_node_unreachable")),
        "body: {body}"
    );
}
