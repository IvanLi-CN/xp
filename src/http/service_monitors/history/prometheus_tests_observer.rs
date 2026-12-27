use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::{HistoryQuality, prometheus_service_monitor_history};

struct EmptyResponder;

impl Respond for EmptyResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": []}
        }))
    }
}

struct HealthyNodeAResponder;

impl Respond for HealthyNodeAResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let query = request
            .url
            .query_pairs()
            .find(|(name, _)| name == "query")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default();
        if query.contains("min_over_time(up{") {
            let start = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "start")
                .and_then(|(_, value)| value.parse::<i64>().ok())
                .unwrap_or(0);
            return ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [{
                    "metric": {"cluster": "cluster-a", "node": "node-a"},
                    "values": [[start, "1"]]
                }]}
            }));
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "success",
            "data": {"resultType": "matrix", "result": []}
        }))
    }
}

fn client(mock: &MockServer) -> crate::prometheus_query::PrometheusQueryClient {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
    config.prometheus_query_url = mock.uri();
    crate::prometheus_query::PrometheusQueryClient::from_config(&config)
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn observer_scrape_outage_marks_history_partial() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(HealthyNodeAResponder)
        .mount(&mock)
        .await;
    let client = client(&mock);
    let start = 1_765_000_000_u64;
    let response = prometheus_service_monitor_history(
        &client,
        "cluster-a",
        "monitor-a",
        start,
        start + 1_800,
        "5m",
        300,
        20,
        None,
        &["node-b".to_string()],
        start + 1_800,
    )
    .await
    .unwrap();
    assert_eq!(response.quality, HistoryQuality::Partial);
}

#[tokio::test]
async fn partial_bucket_does_not_count_previous_slot_at_start_minus_one() {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(EmptyResponder)
        .mount(&mock)
        .await;
    let client = client(&mock);
    let start = 1_765_000_021_u64;
    let end = start + 100;
    let _ = prometheus_service_monitor_history(
        &client,
        "cluster-a",
        "monitor-a",
        start,
        end,
        "5m",
        300,
        20,
        None,
        &[],
        end,
    )
    .await
    .unwrap();
    let expected_queries = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            request
                .url
                .query_pairs()
                .find(|(name, _)| name == "query")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default()
        })
        .filter(|query| query.contains("xp_service_monitor_expected_slot"))
        .collect::<Vec<_>>();
    assert!(!expected_queries.is_empty());
    assert!(
        expected_queries
            .iter()
            .any(|query| query.contains("[100s:60s]")),
        "{expected_queries:?}"
    );
    assert!(
        expected_queries
            .iter()
            .all(|query| !query.contains("[101s:60s]")),
        "{expected_queries:?}"
    );
}
