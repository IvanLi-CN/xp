use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;
use wiremock::MockServer;

use super::prometheus_history::{matrix, mount_responder, query_i64, query_text, range_points};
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
