use axum::http::StatusCode;
use serde_json::{Value, json};
use tower::util::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::{ReconcileHandle, app_with_config, body_json, req_authed, test_config};

struct DynamicResponder {
    handler: Box<dyn Fn(&Request) -> Value + Send + Sync>,
}

impl Respond for DynamicResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json((self.handler)(request))
    }
}

pub(super) fn matrix(labels: Value, values: Vec<(i64, String)>) -> Value {
    let values = values
        .into_iter()
        .map(|(timestamp, value)| json!([timestamp, value]))
        .collect::<Vec<_>>();
    json!({
        "status": "success",
        "data": {
            "resultType": "matrix",
            "result": [{
                "metric": labels,
                "values": values
            }]
        }
    })
}

pub(super) fn empty_matrix() -> Value {
    json!({"status": "success", "data": {"resultType": "matrix", "result": []}})
}

pub(super) fn query_param(request: &Request, key: &str) -> String {
    request
        .url
        .query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

pub(super) fn query_text(request: &Request) -> String {
    query_param(request, "query")
}

pub(super) fn query_i64(request: &Request, key: &str) -> i64 {
    query_param(request, key).parse().unwrap_or(0)
}

pub(super) fn range_points(request: &Request, value: &str) -> Vec<(i64, String)> {
    let start = query_i64(request, "start");
    let end = query_i64(request, "end");
    let step = query_i64(request, "step").max(1);
    let mut points = Vec::new();
    let mut timestamp = start;
    while timestamp <= end && points.len() < 3000 {
        points.push((timestamp, value.to_string()));
        timestamp = timestamp.saturating_add(step);
    }
    points
}

pub(super) fn fixed_points(values: &[(i64, &str)]) -> Vec<(i64, String)> {
    values
        .iter()
        .map(|(timestamp, value)| (*timestamp, (*value).to_string()))
        .collect()
}

pub(super) async fn mount_responder(
    mock: &MockServer,
    handler: impl Fn(&Request) -> Value + Send + Sync + 'static,
) {
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(DynamicResponder {
            handler: Box::new(handler),
        })
        .mount(mock)
        .await;
}

#[tokio::test]
async fn resource_history_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        if query.contains("xp_resource_minute") {
            matrix(
                json!({}),
                fixed_points(&[(1_765_000_080, "10"), (1_765_000_140, "20")]),
            )
        } else if query.contains("xp_resource_samples_captured")
            || query.contains("xp_resource_samples_expected")
        {
            matrix(
                json!({}),
                fixed_points(&[(1_765_000_080, "4"), (1_765_000_140, "4")]),
            )
        } else if query.contains("xp_resource_metric_capability") {
            matrix(
                json!({"capability": "partial"}),
                fixed_points(&[(1_765_000_080, "1"), (1_765_000_140, "1")]),
            )
        } else if query.contains("xp_metrics_replay_overflow") {
            empty_matrix()
        } else {
            matrix(
                json!({}),
                fixed_points(&[(1_765_000_080, "1"), (1_765_000_140, "1")]),
            )
        }
    })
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
            "from=1765000020&to=1765000140&resolution=1m&limit=10"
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
    assert_eq!(body["points"][0]["capability"], "partial");

    let requests = mock.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    let queries = requests.iter().map(query_text).collect::<Vec<_>>();
    for needle in [
        "xp_resource_minute",
        "xp_resource_samples_captured",
        "xp_resource_samples_expected",
        "xp_resource_metric_capability",
        "up{",
        "xp_metrics_replay_overflow",
    ] {
        assert!(
            queries.iter().any(|query| query.contains(needle)),
            "missing {needle} in {queries:?}"
        );
    }
    assert!(queries.iter().any(|query| query.contains("stat=\"last\"")));
    assert!(!queries.iter().any(|query| query.contains("stat=\"min\"")));
    assert!(queries.iter().any(|query| query.contains("offset 1s")));
    assert!(
        queries
            .iter()
            .any(|query| { query.contains("max_over_time(xp_resource_metric_capability") })
    );
    assert!(queries.iter().any(|query| {
        query.contains("up{")
            && query.contains("metrics_path=\"/api/metrics\"")
            && query.contains("min_over_time")
    }));
    for request in requests.iter() {
        assert_eq!(query_i64(request, "start"), 1_765_000_080);
        assert_eq!(query_i64(request, "end"), 1_765_000_140);
    }
    for request in requests {
        assert_eq!(
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer prom-token")
        );
    }
}

#[tokio::test]
async fn resource_history_reports_scrape_gaps_as_partial() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        if query.contains("xp_resource_minute") {
            matrix(json!({}), fixed_points(&[(1_765_000_080, "10")]))
        } else if query.contains("up{") {
            matrix(
                json!({}),
                fixed_points(&[(1_765_000_080, "1"), (1_765_000_140, "0")]),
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
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?metric=cpu_busy_percent&",
            "from=1765000020&to=1765000140&resolution=1m"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let status = response.status();
    let body = body_json(response).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["quality"], "partial");
    assert_eq!(body["gaps"][0]["reason_code"], "prometheus_scrape_gap");
    assert_eq!(body["points"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn resource_history_unaligned_start_is_not_truncated() {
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
        } else if query.contains("xp_metrics_replay_overflow") {
            empty_matrix()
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
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?",
            "metric=cpu_busy_percent&from=1765000010&to=1765000140&",
            "resolution=1m&limit=10"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["quality"], "complete", "body: {body}");
    assert_eq!(body["truncated"], false, "body: {body}");
    assert!(!body["points"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn resource_history_reports_leading_missing_buckets() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        if query.contains("xp_resource_minute") {
            matrix(json!({}), fixed_points(&[(1_765_000_140, "10")]))
        } else if query.contains("up{") {
            matrix(
                json!({}),
                fixed_points(&[(1_765_000_080, "1"), (1_765_000_140, "1")]),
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
    assert_eq!(body["points"].as_array().unwrap().len(), 1, "body: {body}");
    assert!(
        body["gaps"].as_array().is_some_and(|gaps| gaps
            .iter()
            .any(|gap| gap["reason_code"] == "resource_no_sample")),
        "body: {body}"
    );
}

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
        } else if query.contains("xp_metrics_replay_overflow") {
            empty_matrix()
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
    assert!(
        body["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["reason_code"] == "prometheus_scrape_gap")
    );
}

#[tokio::test]
async fn resource_history_queries_filesystem_metric_with_mount_label() {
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
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?",
            "metric=filesystem.root.used_percent&from=1765000020&to=1765000140&",
            "resolution=1m"
        ),
        node_id = node_id
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["metric"], "filesystem.root.used_percent");
    let queries = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(query_text)
        .collect::<Vec<_>>();
    assert!(queries.iter().any(|query| {
        query.contains("xp_resource_minute")
            && query.contains("metric=\"filesystem.used_percent\"")
            && query.contains("mount=\"root\"")
    }));
    assert!(queries.iter().any(|query| {
        query.contains("xp_resource_metric_capability")
            && query.contains("metric=\"filesystem.used_percent\"")
            && query.contains("mount=\"root\"")
    }));
}

#[tokio::test]
async fn resource_history_reports_prometheus_unavailable_without_touching_live_views() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = "http://127.0.0.1:1".to_string();
    config.prometheus_query_timeout_secs = 1;
    let (app, store, _monitor) = app_with_config(&tmp, ReconcileHandle::noop(), config);
    let node_id = {
        let store = store.lock().await;
        store.list_nodes()[0].node_id.clone()
    };
    let history_uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?metric=cpu_busy_percent&",
            "from=1765000020&to=1765000080&resolution=1m"
        ),
        node_id = node_id
    );
    let response = app
        .clone()
        .oneshot(req_authed("GET", &history_uri))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_str),
        Some("prometheus_unavailable")
    );

    let traffic_uri = format!("/api/admin/nodes/{node_id}/traffic?window=24h");
    let response = app
        .clone()
        .oneshot(req_authed("GET", &traffic_uri))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_json(response).await;
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_str),
        Some("prometheus_unavailable")
    );

    let live_uri = format!("/api/admin/nodes/{node_id}/runtime");
    let response = app.oneshot(req_authed("GET", &live_uri)).await.unwrap();
    assert_ne!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn resource_history_does_not_accept_arbitrary_promql() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(empty_matrix()))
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
async fn prometheus_http_5xx_is_reported_as_unavailable() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(503).set_body_string("overloaded"))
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
async fn prometheus_rejected_and_malformed_responses_are_reported_as_query_rejected() {
    for response in [
        ResponseTemplate::new(400).set_body_string("bad query"),
        ResponseTemplate::new(200).set_body_string("not-json"),
    ] {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(response)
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
            "/api/admin/nodes/{node_id}/resources/history?metric=cpu_busy_percent\
             &from=1765000020&to=1765000140&resolution=1m"
        );
        let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = body_json(response).await;
        assert_eq!(
            body.pointer("/error/code").and_then(Value::as_str),
            Some("prometheus_query_rejected")
        );
    }
}

#[tokio::test]
async fn resource_history_limit_truncates_oldest_points() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let query = query_text(request);
        if query.contains("xp_resource_minute") {
            matrix(
                json!({}),
                fixed_points(&[
                    (1_765_000_080, "10"),
                    (1_765_000_140, "20"),
                    (1_765_000_200, "30"),
                ]),
            )
        } else if query.contains("xp_resource_samples_captured")
            || query.contains("xp_resource_samples_expected")
        {
            matrix(
                json!({}),
                fixed_points(&[
                    (1_765_000_080, "4"),
                    (1_765_000_140, "4"),
                    (1_765_000_200, "4"),
                ]),
            )
        } else if query.contains("xp_resource_metric_capability") {
            matrix(
                json!({"capability": "supported"}),
                fixed_points(&[
                    (1_765_000_080, "1"),
                    (1_765_000_140, "1"),
                    (1_765_000_200, "1"),
                ]),
            )
        } else if query.contains("xp_metrics_replay_overflow") {
            empty_matrix()
        } else {
            matrix(
                json!({}),
                fixed_points(&[
                    (1_765_000_080, "1"),
                    (1_765_000_140, "1"),
                    (1_765_000_200, "1"),
                ]),
            )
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
        "/api/admin/nodes/{node_id}/resources/history?metric=cpu_busy_percent\
         &from=1765000020&to=1765000200&resolution=1m&limit=2"
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["points"].as_array().unwrap().len(), 2);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["points"][0]["value"], 20.0);
}

#[tokio::test]
async fn resource_history_90d_chunks_queries_and_marks_limit_truncation_partial() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |request| {
        let value = if query_text(request).contains("xp_metrics_replay_overflow") {
            "0"
        } else {
            "1"
        };
        matrix(json!({}), range_points(request, value))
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
    let now = chrono::Utc::now().timestamp();
    let from = now - 90 * 86_400;
    let uri = format!(
        concat!(
            "/api/admin/nodes/{node_id}/resources/history?",
            "metric=cpu_busy_percent&from={from}&to={now}&resolution=auto&limit=1500"
        ),
        node_id = node_id,
        from = from,
        now = now
    );
    let response = app.oneshot(req_authed("GET", &uri)).await.unwrap();
    let body = body_json(response).await;
    assert_eq!(body["truncated"], true, "body: {body}");
    assert_eq!(body["quality"], "partial", "body: {body}");
    assert_eq!(body["resolution"], "1h", "body: {body}");
    assert_eq!(
        body["points"].as_array().unwrap().len(),
        1_500,
        "body: {body}"
    );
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
            .filter(|query| query.contains("xp_resource_minute"))
            .count()
            >= 2,
        "90-day resource query must be chunked: {queries:?}"
    );
}

#[tokio::test]
async fn node_history_reads_prometheus_when_configured() {
    let mock = MockServer::start().await;
    let test_now = chrono::Utc::now().timestamp();
    mount_responder(&mock, move |request| {
        let query = query_text(request);
        if query.contains("xp_runtime_component_event_timestamp_seconds") {
            let start = query_i64(request, "start");
            json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [{
                    "metric": {"component": "xray", "kind": "restart_requested", "status": "up"},
                    "values": [[start, (test_now - 3_600).to_string()]]
                }]}
            })
        } else if query.contains("xp_runtime_component_status") {
            let transition = test_now - 2 * 86_400;
            let origin = test_now - 89 * 86_400;
            json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [
                    {
                        "metric": {"component": "xp", "status": "up"},
                        "values": [
                            [origin, origin.to_string()],
                            [transition - 300, (transition - 300).to_string()]
                        ]
                    },
                    {
                        "metric": {"component": "xp", "status": "down"},
                        "values": [
                            [transition, transition.to_string()],
                            [test_now, test_now.to_string()]
                        ]
                    }
                ]}
            })
        } else if query.contains("xp_traffic_uplink_bytes_delta") {
            matrix(json!({}), range_points(request, "120"))
        } else if query.contains("xp_traffic_downlink_bytes_delta") {
            matrix(json!({}), range_points(request, "240"))
        } else if query.contains("xp_traffic_bucket_complete") {
            let step = query_i64(request, "step");
            let value = if query.starts_with("count_over_time") {
                if step == 86_400 { "288" } else { "1" }
            } else {
                "1"
            };
            matrix(json!({}), range_points(request, value))
        } else if query.contains("xp_traffic_source_state") {
            let labels = if query.starts_with("timestamp(") {
                json!({"state": "active", "source": "xray"})
            } else {
                json!({"__name__": "xp_traffic_source_state", "state": "active", "source": "xray"})
            };
            matrix(labels, vec![(query_i64(request, "start"), "1".to_string())])
        } else if query.contains("xp_traffic_cycle_uplink_bytes_total") {
            let labels = if query.starts_with("timestamp(") {
                json!({"mode": "monthly"})
            } else {
                json!({"__name__": "xp_traffic_cycle_uplink_bytes_total", "mode": "monthly"})
            };
            matrix(
                labels,
                vec![(query_i64(request, "start"), "1000".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_downlink_bytes_total") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_downlink_bytes_total", "mode": "monthly"}),
                vec![(query_i64(request, "start"), "2000".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_complete") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_complete", "mode": "monthly"}),
                vec![(query_i64(request, "start"), "1".to_string())],
            )
        } else if query.contains("xp_traffic_last_sample_timestamp_seconds") {
            matrix(
                json!({}),
                vec![(
                    query_i64(request, "start"),
                    query_i64(request, "end").to_string(),
                )],
            )
        } else if query.contains("xp_traffic_cycle_start_timestamp_seconds") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_start_timestamp_seconds", "mode": "monthly"}),
                vec![(query_i64(request, "start"), "1767225600".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_end_timestamp_seconds") {
            matrix(
                json!({"__name__": "xp_traffic_cycle_end_timestamp_seconds", "mode": "monthly"}),
                vec![(query_i64(request, "start"), "1769904000".to_string())],
            )
        } else if query.contains("xp_traffic_cycle_tracking_since_timestamp_seconds") {
            matrix(
                json!({
                    "__name__": "xp_traffic_cycle_tracking_since_timestamp_seconds",
                    "mode": "monthly"
                }),
                vec![(query_i64(request, "start"), "1767225600".to_string())],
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
    let uri = format!("/api/admin/nodes/{node_id}/history");
    let request_started = chrono::Utc::now().timestamp();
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
    assert_eq!(
        body["history"]["traffic"]["cycle"]["start_at"],
        "2026-01-01T00:00:00+00:00"
    );
    assert_eq!(
        body["history"]["traffic"]["cycle"]["end_at"],
        "2026-02-01T00:00:00+00:00"
    );
    let history = &body["history"];
    let daily_components = history["daily_component_status"]
        .as_array()
        .expect("daily component status array");
    assert!(!daily_components.is_empty(), "body: {body}");
    assert!(
        daily_components.len() <= 4,
        "carry-forward detected: {body}"
    );
    for day in daily_components {
        let date = day["date"].as_str().unwrap();
        for component in day["components"].as_array().unwrap() {
            assert!(
                component["observed_at"].as_str().unwrap().starts_with(date),
                "component observation leaked across days: {day}"
            );
        }
    }
    let events = history["component_status_events"]
        .as_array()
        .expect("component status events array");
    assert!(
        events.iter().any(|event| {
            event["message"]
                .as_str()
                .is_some_and(|message| message.contains("status changed"))
        }),
        "body: {body}"
    );
    let restart = events
        .iter()
        .find(|event| {
            event["message"]
                .as_str()
                .is_some_and(|message| message.contains("restart requested"))
        })
        .expect("restart lifecycle event is preserved");
    assert!(restart.get("from_status").is_none(), "body: {body}");
    assert!(
        restart["event_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("prom:")),
        "body: {body}"
    );
    assert_eq!(history["sampling"]["state"], "active", "body: {body}");
    assert_eq!(history["sampling"]["source"], "xray", "body: {body}");
    assert!(
        history["traffic"]["five_minute"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["complete"] == true)),
        "body: {body}"
    );
    assert!(
        history["traffic"]["daily"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["complete"] == true)),
        "body: {body}"
    );
    let daily_traffic = history["daily_traffic"]
        .as_array()
        .expect("daily traffic array");
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let historical = daily_traffic
        .iter()
        .find(|item| item["date"] != today)
        .expect("historical daily traffic");
    let date = historical["date"].as_str().unwrap();
    let day_start = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    assert_eq!(
        historical["updated_at"],
        (day_start + chrono::Duration::days(1)).to_rfc3339(),
        "body: {body}"
    );
    if let Some(current) = daily_traffic.iter().find(|item| item["date"] == today) {
        let updated = chrono::DateTime::parse_from_rfc3339(current["updated_at"].as_str().unwrap())
            .unwrap()
            .timestamp();
        assert!(updated >= request_started - 5, "body: {body}");
    }
    let requests = mock.received_requests().await.unwrap();
    let queries = requests.iter().map(query_text).collect::<Vec<_>>();
    assert!(
        queries
            .iter()
            .any(|query| query.contains("xp_traffic_cycle_start_timestamp_seconds"))
    );
    assert!(requests.iter().any(|request| {
        query_text(request).contains("xp_runtime_component_status")
            && query_param(request, "step") == "300"
    }));
    assert!(
        queries
            .iter()
            .any(|query| { query.contains("xp_metrics_replay_overflow") })
    );
    let now = chrono::Utc::now().timestamp();
    assert!(requests.iter().any(|request| {
        query_text(request).contains("xp_traffic_uplink_bytes_delta")
            && query_param(request, "step") == "86400"
            && query_i64(request, "start") < now - 80 * 86_400
    }));
}

#[test]
fn prometheus_query_token_requires_https_outside_loopback() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_token = "prom-token".to_string();
    config.prometheus_query_url = "http://prometheus.example.com:9090".to_string();
    assert!(crate::prometheus_query::PrometheusQueryClient::from_config(&config).is_err());
    config.prometheus_query_url = "http://127.0.0.1:9090".to_string();
    assert!(
        crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .is_some()
    );
    config.prometheus_query_url = "https://prometheus.example.com".to_string();
    assert!(
        crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn deleted_service_monitor_history_is_not_found() {
    let mock = MockServer::start().await;
    mount_responder(&mock, |_| empty_matrix()).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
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
        crate::state::DesiredStateCommand::DeleteServiceMonitor {
            monitor_id: "monitor-a".to_string(),
            expected_revision: 1,
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let response = app
        .oneshot(req_authed(
            "GET",
            "/api/admin/monitors/monitor-a/history?from=1765000000&to=1765003600",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(mock.received_requests().await.unwrap().is_empty());
}
