use std::collections::BTreeMap;

use super::super::{HistoryGap, HistoryPoint, HistoryQuality, ServiceMonitorHistoryResponse};
use super::escape_label;
use crate::{http::ApiError, uptime_monitor::ObservationRollup};

#[derive(Default)]
struct ServiceMonitorBucketData {
    executed: ObservationRollup,
    expected: f64,
    latency_count: f64,
    latency_sum: f64,
    latency_min: Option<f64>,
    latency_max: Option<f64>,
}

fn expected_slot_query(selector: &str, range: &str, offset: bool, observer_filter: bool) -> String {
    let inner = format!(
        concat!(
            "max by (monitor_id, cluster) ",
            "(last_over_time(xp_service_monitor_expected_slot{{{selector}}}[60s]))"
        ),
        selector = selector
    );
    let value = if observer_filter {
        format!("({inner} * 0 + 1)")
    } else {
        format!("({inner})")
    };
    if offset {
        format!("sum_over_time({value}[{range}:60s] offset 1s)")
    } else {
        format!("sum_over_time({value}[{range}:60s])")
    }
}

fn service_monitor_queries(
    selector: &str,
    range: &str,
    expected_range: &str,
    offset: bool,
    observer_filter: bool,
) -> [String; 6] {
    let suffix = if offset { " offset 1s" } else { "" };
    [
        format!("count_over_time(xp_service_monitor_result{{{selector}}}[{range}]{suffix})"),
        expected_slot_query(selector, expected_range, offset, observer_filter),
        format!("count_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}]{suffix})"),
        format!("sum_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}]{suffix})"),
        format!("min_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}]{suffix})"),
        format!("max_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}]{suffix})"),
    ]
}

fn record_service_monitor_series(
    buckets: &mut BTreeMap<u64, ServiceMonitorBucketData>,
    series: &[crate::prometheus_query::MatrixSeries],
    bucket_for: impl Fn(f64) -> u64,
    kind: usize,
    observer_filter: Option<&str>,
) {
    for series in series {
        let node = series.labels.get("node").cloned().unwrap_or_default();
        if kind != 1 && observer_filter.is_some_and(|filter| filter != node) {
            continue;
        }
        let result = series
            .labels
            .get("result")
            .map(String::as_str)
            .unwrap_or("suspended");
        for (timestamp, value) in &series.values {
            let bucket = bucket_for(*timestamp);
            let data = buckets.entry(bucket).or_default();
            match kind {
                0 => {
                    let count = value.max(0.0).round() as u64;
                    if count == 0 {
                        continue;
                    }
                    data.executed.executed = data.executed.executed.saturating_add(count);
                    match result {
                        "success" => {
                            data.executed.successes = data.executed.successes.saturating_add(count)
                        }
                        "failure" => {
                            data.executed.failures = data.executed.failures.saturating_add(count)
                        }
                        "unsupported" => {
                            data.executed.unsupported =
                                data.executed.unsupported.saturating_add(count)
                        }
                        _ => {
                            data.executed.suspended = data.executed.suspended.saturating_add(count)
                        }
                    }
                }
                1 => {
                    data.expected = data.expected.max(value.max(0.0));
                }
                2 => {
                    data.latency_count += value.max(0.0).round();
                }
                3 => {
                    data.latency_sum += value.max(0.0).round();
                }
                4 => {
                    let value = value.max(0.0).round();
                    data.latency_min =
                        Some(data.latency_min.map_or(value, |current| current.min(value)));
                }
                5 => {
                    let value = value.max(0.0).round();
                    data.latency_max =
                        Some(data.latency_max.map_or(value, |current| current.max(value)));
                }
                _ => {}
            }
        }
    }
}

struct ServiceMonitorBucketQuery<'a> {
    selector: &'a str,
    start: u64,
    end: u64,
    step: u64,
    first_bucket: u64,
    last_bucket: u64,
    observer_filter: Option<&'a str>,
}

async fn fetch_service_monitor_buckets(
    client: &crate::prometheus_query::PrometheusQueryClient,
    query: ServiceMonitorBucketQuery<'_>,
) -> Result<BTreeMap<u64, ServiceMonitorBucketData>, ApiError> {
    let ServiceMonitorBucketQuery {
        selector,
        start,
        end,
        step,
        first_bucket,
        last_bucket,
        observer_filter,
    } = query;
    let mut buckets = BTreeMap::new();
    let mut full_first = None;
    let mut full_last = None;
    let mut partial = Vec::new();
    let mut bucket = first_bucket;
    while bucket <= last_bucket {
        let lo = bucket.max(start);
        let hi = bucket.saturating_add(step.saturating_sub(1)).min(end);
        if lo == bucket && hi == bucket.saturating_add(step.saturating_sub(1)) {
            full_first.get_or_insert(bucket);
            full_last = Some(bucket);
        } else {
            partial.push((bucket, lo, hi));
        }
        let Some(next) = bucket.checked_add(step) else {
            break;
        };
        bucket = next;
    }
    if let (Some(first), Some(last)) = (full_first, full_last) {
        let range = format!("{step}s");
        let queries =
            service_monitor_queries(selector, &range, &range, true, observer_filter.is_some());
        let results = tokio::join!(
            client.query_range(
                &queries[0],
                (first + step) as i64,
                (last + step) as i64,
                step
            ),
            client.query_range(
                &queries[1],
                (first + step) as i64,
                (last + step) as i64,
                step
            ),
            client.query_range(
                &queries[2],
                (first + step) as i64,
                (last + step) as i64,
                step
            ),
            client.query_range(
                &queries[3],
                (first + step) as i64,
                (last + step) as i64,
                step
            ),
            client.query_range(
                &queries[4],
                (first + step) as i64,
                (last + step) as i64,
                step
            ),
            client.query_range(
                &queries[5],
                (first + step) as i64,
                (last + step) as i64,
                step
            ),
        );
        let series = [
            results.0, results.1, results.2, results.3, results.4, results.5,
        ];
        for (kind, series) in series.into_iter().enumerate() {
            let series = series.map_err(crate::http::prometheus_history::api_error)?;
            record_service_monitor_series(
                &mut buckets,
                &series,
                |timestamp| (timestamp.floor() as u64).saturating_sub(step),
                kind,
                observer_filter,
            );
        }
    }
    for (bucket_start, lo, hi) in partial {
        let range = format!("{}s", hi.saturating_sub(lo).saturating_add(1).max(1));
        let expected_span = if hi > lo {
            hi - lo
        } else if lo % 60 == 0 {
            1
        } else {
            0
        };
        let expected_range = format!("{}s", expected_span.max(1));
        let mut queries = service_monitor_queries(
            selector,
            &range,
            &expected_range,
            false,
            observer_filter.is_some(),
        );
        if expected_span == 0 {
            queries[1] = "vector(0)".to_string();
        }
        let results = tokio::join!(
            client.query_range(&queries[0], hi as i64, hi as i64, 60),
            client.query_range(&queries[1], hi as i64, hi as i64, 60),
            client.query_range(&queries[2], hi as i64, hi as i64, 60),
            client.query_range(&queries[3], hi as i64, hi as i64, 60),
            client.query_range(&queries[4], hi as i64, hi as i64, 60),
            client.query_range(&queries[5], hi as i64, hi as i64, 60),
        );
        let series = [
            results.0, results.1, results.2, results.3, results.4, results.5,
        ];
        for (kind, series) in series.into_iter().enumerate() {
            let series = series.map_err(crate::http::prometheus_history::api_error)?;
            record_service_monitor_series(
                &mut buckets,
                &series,
                |_| bucket_start,
                kind,
                observer_filter,
            );
        }
    }
    Ok(buckets)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prometheus_service_monitor_history(
    client: &crate::prometheus_query::PrometheusQueryClient,
    cluster_id: &str,
    monitor_id: &str,
    start: u64,
    end: u64,
    resolution: &str,
    seconds: u64,
    limit: usize,
    observer_filter: Option<&str>,
    observer_nodes: &[String],
    now: u64,
) -> Result<ServiceMonitorHistoryResponse, ApiError> {
    let escaped_cluster = escape_label(cluster_id);
    let selector = format!(
        "monitor_id=\"{}\",cluster=\"{}\"",
        escape_label(monitor_id),
        escaped_cluster
    );
    if end.saturating_sub(start) > u64::try_from(client.max_window_seconds()).unwrap_or(0) {
        return Err(ApiError::invalid_request(
            "service monitor history window exceeds configured maximum",
        ));
    }
    let step = seconds.max(60);
    let max_span = (crate::prometheus_query::MAX_QUERY_POINTS as u64 - 1).saturating_mul(step);
    let query_start = start.max(end.saturating_sub(max_span));
    let truncated_by_budget = query_start > start;
    let first_bucket = query_start / step * step;
    let last_bucket = end / step * step;
    if first_bucket > last_bucket {
        return Ok(ServiceMonitorHistoryResponse {
            monitor_id: monitor_id.to_string(),
            resolution: resolution.to_string(),
            coverage_percent: None,
            watermark_unix_seconds: None,
            freshness_seconds: None,
            quality: HistoryQuality::Partial,
            points: Vec::new(),
            truncated: true,
            gaps: Vec::new(),
            skew_seconds: 0,
        });
    }
    let mut buckets = fetch_service_monitor_buckets(
        client,
        ServiceMonitorBucketQuery {
            selector: &selector,
            start,
            end,
            step,
            first_bucket,
            last_bucket,
            observer_filter,
        },
    )
    .await?;
    let observed_selector = match observer_filter {
        Some(observer) => format!("{selector},node=\"{}\"", escape_label(observer)),
        None => selector.clone(),
    };
    let observed_range = end
        .saturating_sub(query_start)
        .saturating_add(1)
        .max(1)
        .min(
            u64::try_from(client.max_window_seconds())
                .unwrap_or(1)
                .max(1),
        );
    let observed_query = format!(
        concat!(
            "max_over_time(xp_service_monitor_observed_timestamp_seconds{{",
            "{observed_selector}}}[{observed_range}s])"
        ),
        observed_selector = observed_selector,
        observed_range = observed_range
    );
    let capture_gap_query = format!(
        "max_over_time(xp_service_monitor_capture_gap_truncated{{{selector}}}[{observed_range}s])"
    );
    let scrape_query = format!(
        concat!(
            "min_over_time(up{{cluster=\"{escaped_cluster}\",",
            "metrics_path=\"/api/metrics/monitors\"}}[{observed_range}s])"
        ),
        escaped_cluster = escaped_cluster,
        observed_range = observed_range
    );
    let (observed_series, capture_gap_series, scrape_series) = tokio::join!(
        client.query_range(&observed_query, end as i64, end as i64, 60),
        client.query_range(&capture_gap_query, end as i64, end as i64, 60),
        client.query_range(&scrape_query, end as i64, end as i64, 60),
    );
    let observed_series = observed_series.map_err(crate::http::prometheus_history::api_error)?;
    let capture_gap_truncated = capture_gap_series
        .map_err(crate::http::prometheus_history::api_error)?
        .iter()
        .flat_map(|series| series.values.iter())
        .any(|(_, value)| *value >= 0.5);
    let scrape_series = scrape_series.map_err(crate::http::prometheus_history::api_error)?;
    let effective_observers = match observer_filter {
        Some(observer) => vec![observer],
        None => observer_nodes.iter().map(String::as_str).collect(),
    };
    let scrape_available = if effective_observers.is_empty() {
        scrape_series
            .iter()
            .flat_map(|series| series.values.iter())
            .any(|(_, value)| *value >= 0.5)
    } else {
        effective_observers.iter().all(|observer| {
            scrape_series.iter().any(|series| {
                series
                    .labels
                    .get("node")
                    .is_some_and(|node| node == observer)
                    && series.values.iter().any(|(_, value)| *value >= 0.5)
            })
        })
    };
    let latest_observed_at = observed_series
        .iter()
        .flat_map(|series| series.values.iter())
        .map(|(_, value)| value.max(0.0).round() as u64)
        .max();
    let bucket_count = last_bucket
        .saturating_sub(first_bucket)
        .saturating_div(step)
        .saturating_add(1);
    let visible_bucket_count = bucket_count.min(u64::try_from(limit).unwrap_or(u64::MAX));
    let visible_first_bucket =
        last_bucket.saturating_sub(visible_bucket_count.saturating_sub(1).saturating_mul(step));
    let mut bucket_start = visible_first_bucket;
    let mut missing_expected_snapshot = false;
    let mut points = Vec::new();
    while bucket_start <= last_bucket {
        let mut data = buckets.remove(&bucket_start).unwrap_or_default();
        let bucket_end = bucket_start
            .saturating_add(seconds.saturating_sub(1))
            .min(end);
        let expected = data.expected.max(0.0).round() as u64;
        if expected == 0 && data.executed.executed > 0 {
            missing_expected_snapshot = true;
        }
        data.executed.expected = expected.max(data.executed.executed);
        let latency_count = data.latency_count.max(0.0).round() as u64;
        if latency_count > 0 {
            data.executed.latency_count = latency_count;
            data.executed.latency_sum_ms = data.latency_sum.max(0.0).round() as u64;
            data.executed.latency_min_ms = data.latency_min.map(|value| value.round() as u32);
            data.executed.latency_max_ms = data.latency_max.map(|value| value.round() as u32);
        }
        points.push(HistoryPoint {
            start_unix_seconds: bucket_start,
            end_unix_seconds: bucket_end,
            availability_percent: data.executed.availability_percent(),
            coverage_percent: data.executed.coverage_percent(),
            rollup: data.executed,
        });
        let Some(next) = bucket_start.checked_add(step) else {
            break;
        };
        bucket_start = next;
    }
    let truncated = truncated_by_budget || bucket_count > u64::try_from(limit).unwrap_or(u64::MAX);
    if truncated {
        points.drain(..points.len().saturating_sub(limit));
    }
    let expected = points
        .iter()
        .map(|point| point.rollup.expected)
        .sum::<u64>();
    let executed = points
        .iter()
        .map(|point| point.rollup.executed)
        .sum::<u64>();
    let gaps = points
        .iter()
        .filter(|point| point.rollup.executed < point.rollup.expected)
        .map(|point| HistoryGap {
            start_unix_seconds: point.start_unix_seconds,
            end_unix_seconds: point.end_unix_seconds,
            expected: point.rollup.expected,
            executed: point.rollup.executed,
        })
        .collect::<Vec<_>>();
    let quality = if truncated
        || missing_expected_snapshot
        || capture_gap_truncated
        || !scrape_available
        || !gaps.is_empty()
        || points.is_empty()
    {
        HistoryQuality::Partial
    } else {
        HistoryQuality::Complete
    };
    Ok(ServiceMonitorHistoryResponse {
        monitor_id: monitor_id.to_string(),
        resolution: resolution.to_string(),
        coverage_percent: (expected > 0).then(|| executed as f64 * 100.0 / expected as f64),
        watermark_unix_seconds: latest_observed_at,
        freshness_seconds: latest_observed_at.map(|observed| now.saturating_sub(observed)),
        quality,
        points,
        truncated,
        gaps,
        skew_seconds: 0,
    })
}

#[cfg(test)]
#[path = "prometheus_tests_observer.rs"]
mod prometheus_observer_tests;

#[cfg(test)]
mod prometheus_tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    struct Responder;

    impl Respond for Responder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let query = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "query")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            if query.contains("xp_service_monitor_capture_gap_truncated") {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "status": "success",
                    "data": {"resultType": "matrix", "result": []}
                }));
            }
            let start = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "start")
                .and_then(|(_, value)| value.parse::<i64>().ok())
                .unwrap_or(0);
            let (labels, value) = if query.contains("xp_service_monitor_result") {
                (json!({"node": "node-a", "result": "success"}), "1")
            } else if query.contains("xp_service_monitor_expected_slot") {
                (json!({"monitor_id": "monitor-a"}), "2")
            } else if query.contains("xp_service_monitor_latency_ms") {
                if query.starts_with("sum_over_time") {
                    (json!({"node": "node-a"}), "50")
                } else {
                    (json!({"node": "node-a"}), "1")
                }
            } else {
                (json!({"node": "node-a"}), "1765000060")
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": [{
                    "metric": labels,
                    "values": [[start, value]]
                }]}
            }))
        }
    }

    #[tokio::test]
    async fn prometheus_history_aggregates_observations_and_expected_slots() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(Responder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
        let start = 1_765_000_000_u64;
        let end = start + 3600;
        let response = prometheus_service_monitor_history(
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
        assert!(!response.points.is_empty());
        assert_eq!(response.points[0].rollup.executed, 1);
        assert_eq!(response.points[0].rollup.expected, 2);
        assert_eq!(response.points[0].rollup.successes, 1);
        assert!(!response.gaps.is_empty());
        assert_eq!(response.quality, HistoryQuality::Partial);
        assert_eq!(response.watermark_unix_seconds, Some(1_765_000_060));
        let requests = mock.received_requests().await.unwrap();
        assert!(requests.len() >= 7);
        assert!(requests.iter().any(|request| {
            request
                .url
                .query_pairs()
                .any(|(name, value)| name == "query" && value.contains("offset 1s"))
        }));
        assert!(requests.iter().any(|request| {
            request.url.query_pairs().any(|(name, value)| {
                name == "query"
                    && value.contains("xp_service_monitor_expected_slot")
                    && value.contains("max by (monitor_id, cluster)")
                    && value.contains("[60s]")
            })
        }));
    }

    struct EmptyResponder;

    impl Respond for EmptyResponder {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {"resultType": "matrix", "result": []}
            }))
        }
    }

    struct HealthyEmptyResponder;

    impl Respond for HealthyEmptyResponder {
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

    #[tokio::test]
    async fn empty_buckets_with_healthy_scrape_are_complete() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(HealthyEmptyResponder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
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
            &[],
            start + 1_800,
        )
        .await
        .unwrap();
        assert_eq!(response.quality, HistoryQuality::Complete);
        assert!(
            mock.received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| {
                    request.url.query_pairs().any(|(name, value)| {
                        name == "query"
                            && value.contains("min_over_time(up{")
                            && value.contains("metrics_path=\"/api/metrics/monitors\"")
                    })
                })
        );
        assert!(
            response
                .points
                .iter()
                .all(|point| point.rollup.expected == 0)
        );
    }

    #[tokio::test]
    async fn empty_buckets_without_scrape_are_partial() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(EmptyResponder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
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
            &[],
            start + 1_800,
        )
        .await
        .unwrap();
        assert_eq!(response.quality, HistoryQuality::Partial);
    }

    #[tokio::test]
    async fn partial_buckets_query_only_the_requested_window() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(EmptyResponder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
        let start = 1_765_000_010_u64;
        let end = 1_765_000_350_u64;
        let response = prometheus_service_monitor_history(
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
        assert!(!response.points.is_empty());
        let requests = mock.received_requests().await.unwrap();
        assert!(requests.iter().all(|request| {
            request
                .url
                .query_pairs()
                .find(|(name, _)| name == "end")
                .and_then(|(_, value)| value.parse::<u64>().ok())
                .is_some_and(|value| value <= end)
        }));
        let queries = requests
            .iter()
            .filter_map(|request| {
                request
                    .url
                    .query_pairs()
                    .find(|(name, _)| name == "query")
                    .map(|(_, value)| value.into_owned())
            })
            .collect::<Vec<_>>();
        assert!(queries.iter().any(|query| query.contains("[190s")));
        assert!(queries.iter().any(|query| query.contains("[151s")));
    }

    #[tokio::test]
    async fn observer_filter_is_applied_and_oversized_window_is_rejected() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(HealthyEmptyResponder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        config.prometheus_query_max_window_days = 1;
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
        let start = 1_765_000_000_u64;
        let end = start + 1_800;
        let response = prometheus_service_monitor_history(
            &client,
            "cluster-a",
            "monitor-a",
            start,
            end,
            "5m",
            300,
            20,
            Some("node-a"),
            &[],
            end,
        )
        .await
        .unwrap();
        assert_eq!(response.quality, HistoryQuality::Complete);
        let requests = mock.received_requests().await.unwrap();
        assert!(requests.iter().any(|request| {
            request.url.query_pairs().any(|(name, value)| {
                name == "query"
                    && value.contains("xp_service_monitor_observed_timestamp_seconds")
                    && value.contains("node=\"node-a\"")
            })
        }));
        let err = prometheus_service_monitor_history(
            &client,
            "cluster-a",
            "monitor-a",
            start,
            start + 2 * 86_400,
            "1h",
            3_600,
            20,
            None,
            &[],
            start + 2 * 86_400,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("maximum"));
    }

    #[tokio::test]
    async fn capture_gap_truncation_marks_history_partial() {
        struct TruncatedResponder;
        impl Respond for TruncatedResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let query = request
                    .url
                    .query_pairs()
                    .find(|(name, _)| name == "query")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                if query.contains("xp_service_monitor_capture_gap_truncated") {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "status": "success",
                        "data": {"resultType": "matrix", "result": [{
                            "metric": {"monitor_id": "monitor-a"},
                            "values": [[1_765_000_000, "1"]]
                        }]}
                    }));
                }
                ResponseTemplate::new(200).set_body_json(json!({
                    "status": "success",
                    "data": {"resultType": "matrix", "result": []}
                }))
            }
        }
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(TruncatedResponder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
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
            &[],
            start + 1_800,
        )
        .await
        .unwrap();
        assert_eq!(response.quality, HistoryQuality::Partial);
    }

    #[tokio::test]
    async fn observer_filter_excludes_other_node_series() {
        struct FilterResponder;
        impl Respond for FilterResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let query = request
                    .url
                    .query_pairs()
                    .find(|(name, _)| name == "query")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                let start = request
                    .url
                    .query_pairs()
                    .find(|(name, _)| name == "start")
                    .and_then(|(_, value)| value.parse::<i64>().ok())
                    .unwrap_or(0);
                let series = |labels: serde_json::Value, value: &str| {
                    let values = vec![(start, value)];
                    json!({"metric": labels, "values": values})
                };
                let result = if query.contains("xp_service_monitor_result") {
                    vec![
                        series(json!({"node": "node-a", "result": "success"}), "1"),
                        series(json!({"node": "node-b", "result": "success"}), "1"),
                    ]
                } else if query.contains("xp_service_monitor_expected_slot") {
                    vec![series(json!({"monitor_id": "monitor-a"}), "2")]
                } else if query.contains("xp_service_monitor_latency_ms") {
                    let (a, b) = if query.starts_with("sum_over_time") {
                        ("50", "500")
                    } else if query.starts_with("min_over_time") {
                        ("10", "100")
                    } else if query.starts_with("max_over_time") {
                        ("20", "200")
                    } else {
                        ("1", "1")
                    };
                    vec![
                        series(json!({"node": "node-a"}), a),
                        series(json!({"node": "node-b"}), b),
                    ]
                } else if query.contains("xp_service_monitor_observed_timestamp_seconds") {
                    vec![series(json!({"node": "node-a"}), "1765000060")]
                } else if query.contains("min_over_time(up{") {
                    vec![series(json!({"node": "node-a"}), "1")]
                } else {
                    Vec::new()
                };
                ResponseTemplate::new(200).set_body_json(json!({
                    "status": "success",
                    "data": {"resultType": "matrix", "result": result}
                }))
            }
        }
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .respond_with(FilterResponder)
            .mount(&mock)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::http::tests::test_config(tmp.path().to_path_buf());
        config.prometheus_query_url = mock.uri();
        let client = crate::prometheus_query::PrometheusQueryClient::from_config(&config)
            .unwrap()
            .unwrap();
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
            Some("node-a"),
            &[],
            start + 1_800,
        )
        .await
        .unwrap();
        let point = &response.points[0].rollup;
        assert_eq!(point.executed, 1, "other observer must not be counted");
        assert_eq!(point.successes, 1);
        assert_eq!(point.expected, 2);
        assert_eq!(point.latency_count, 1);
        assert_eq!(point.latency_sum_ms, 50);
        assert_eq!(point.latency_min_ms, Some(10));
        assert_eq!(point.latency_max_ms, Some(20));
    }
}
