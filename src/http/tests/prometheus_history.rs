use axum::http::StatusCode;
use serde_json::{Value, json};
use tower::util::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

fn query_response(values: &[(i64, &str)]) -> Value {
    let values = values
        .iter()
        .map(|(timestamp, value)| json!([timestamp, value]))
        .collect::<Vec<_>>();
    json!({
        "status": "success",
        "data": {
            "resultType": "matrix",
            "result": [{
                "metric": {},
                "values": values
            }]
        }
    })
}

#[tokio::test]
async fn resource_history_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(query_response(&[
            (1_765_000_020, "10"),
            (1_765_000_080, "20"),
        ])))
        .expect(3)
        .mount(&mock)
        .await;

    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    config.prometheus_query_token = "prom-token".to_string();
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?metric=cpu_busy_percent&",
            "from=1765000020&to=1765000080&resolution=1m&limit=10"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["metric"], "cpu_busy_percent");
    assert_eq!(body["resolution"], "1m");
    assert_eq!(body["quality"], "complete");
    assert_eq!(body["points"].as_array().unwrap().len(), 2);
    assert_eq!(body["points"][0]["value"], 10.0);
    assert_eq!(body["points"][1]["value"], 20.0);

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests {
        assert_eq!(
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer prom-token")
        );
        let query = request.url.query().unwrap();
        assert!(
            query.contains("xp_resource_minute")
                || query.contains("xp_resource_samples_captured")
                || query.contains("xp_resource_samples_expected")
        );
        assert!(!query.contains("stat=%22min%22"));
    }
}

#[tokio::test]
async fn resource_history_reports_prometheus_unavailable_without_touching_other_views() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = "http://127.0.0.1:1".to_string();
    config.prometheus_query_timeout_secs = 1;
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?metric=cpu_busy_percent&",
            "from=1765000020&to=1765000080&resolution=1m"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_str),
        Some("prometheus_unavailable")
    );
}

#[tokio::test]
async fn resource_history_does_not_accept_arbitrary_promql() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(query_response(&[])))
        .expect(0)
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
    let uri = format!(
        "/api/admin/nodes/{node_id}/resources/history?metric=up&from=1765000020&to=1765000080"
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn tcp_connections_history_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(query_response(&[
            (1_765_000_020, "5"),
            (1_765_000_080, "7"),
        ])))
        .expect(2)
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
    let uri = format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["quality"], "complete");
    assert!(
        body["total"]["points"]
            .as_array()
            .is_some_and(|points| !points.is_empty()),
        "body: {body}"
    );
}

#[tokio::test]
async fn node_traffic_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(query_response(&[
            (1_765_000_020, "120"),
            (1_765_000_320, "240"),
        ])))
        .expect(7)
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
    let uri = format!("/api/admin/nodes/{node_id}/traffic?window=24h");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(
        body["traffic"]["current"]
            .as_array()
            .is_some_and(|points| !points.is_empty()),
        "body: {body}"
    );
}

#[tokio::test]
async fn node_history_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(query_response(&[(1_765_000_020, "120")])),
        )
        .expect(11)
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
    let uri = format!("/api/admin/nodes/{node_id}/history");
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(
        body["history"]["daily_traffic"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "body: {body}"
    );
}
