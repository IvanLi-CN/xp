use std::collections::BTreeMap;

use super::super::{HistoryGap, HistoryPoint, HistoryQuality, ServiceMonitorHistoryResponse};
use super::escape_label;
use crate::{http::ApiError, uptime_monitor::ObservationRollup};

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
    now: u64,
) -> Result<ServiceMonitorHistoryResponse, ApiError> {
    let selector = format!(
        "monitor_id=\"{}\",cluster=\"{}\"",
        escape_label(monitor_id),
        escape_label(cluster_id)
    );
    let step = seconds.max(60);
    let max_span = (crate::prometheus_query::MAX_QUERY_POINTS as u64 - 1).saturating_mul(step);
    let query_start = start.max(end.saturating_sub(max_span));
    let truncated_by_budget = query_start > start;
    let first_bucket = query_start / step * step;
    let last_bucket = end / step * step;
    let range = format!("{step}s");
    let result_query =
        format!("count_over_time(xp_service_monitor_result{{{selector}}}[{range}] offset 1s)");
    let expected_count_query = format!(
        "count_over_time(xp_service_monitor_expected_observers{{{selector}}}[{range}] offset 1s)"
    );
    let expected_max_query = format!(
        "max_over_time(xp_service_monitor_expected_observers{{{selector}}}[{range}] offset 1s)"
    );
    let latency_count_query =
        format!("count_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}] offset 1s)");
    let latency_sum_query =
        format!("sum_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}] offset 1s)");
    let latency_min_query =
        format!("min_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}] offset 1s)");
    let latency_max_query =
        format!("max_over_time(xp_service_monitor_latency_ms{{{selector}}}[{range}] offset 1s)");
    let observed_query = format!(
        "max_over_time(xp_service_monitor_observed_timestamp_seconds{{{selector}}}[{}s])",
        end.saturating_sub(start).max(1)
    );
    let eval_start = first_bucket.saturating_add(step);
    let eval_end = last_bucket.saturating_add(step);
    let (
        result_series,
        expected_count_series,
        expected_max_series,
        latency_count_series,
        latency_sum_series,
        latency_min_series,
        latency_max_series,
        observed_series,
    ) = tokio::join!(
        client.query_range(&result_query, eval_start as i64, eval_end as i64, step),
        client.query_range(
            &expected_count_query,
            eval_start as i64,
            eval_end as i64,
            step
        ),
        client.query_range(
            &expected_max_query,
            eval_start as i64,
            eval_end as i64,
            step
        ),
        client.query_range(
            &latency_count_query,
            eval_start as i64,
            eval_end as i64,
            step
        ),
        client.query_range(&latency_sum_query, eval_start as i64, eval_end as i64, step),
        client.query_range(&latency_min_query, eval_start as i64, eval_end as i64, step),
        client.query_range(&latency_max_query, eval_start as i64, eval_end as i64, step),
        client.query_range(&observed_query, now as i64, now as i64, 60),
    );
    let result_series = result_series.map_err(crate::http::prometheus_history::api_error)?;
    let expected_count_series =
        expected_count_series.map_err(crate::http::prometheus_history::api_error)?;
    let expected_max_series =
        expected_max_series.map_err(crate::http::prometheus_history::api_error)?;
    let latency_count_series =
        latency_count_series.map_err(crate::http::prometheus_history::api_error)?;
    let latency_sum_series =
        latency_sum_series.map_err(crate::http::prometheus_history::api_error)?;
    let latency_min_series =
        latency_min_series.map_err(crate::http::prometheus_history::api_error)?;
    let latency_max_series =
        latency_max_series.map_err(crate::http::prometheus_history::api_error)?;
    let observed_series = observed_series.map_err(crate::http::prometheus_history::api_error)?;
    let mut executed = BTreeMap::<u64, ObservationRollup>::new();
    let mut expected_counts = BTreeMap::<(u64, String), f64>::new();
    let mut expected_max = BTreeMap::<(u64, String), f64>::new();
    let mut latency_counts = BTreeMap::<(u64, String), f64>::new();
    let mut latency_sums = BTreeMap::<(u64, String), f64>::new();
    let mut latency_mins = BTreeMap::<(u64, String), f64>::new();
    let mut latency_maxs = BTreeMap::<(u64, String), f64>::new();
    for series in &result_series {
        let node = series.labels.get("node").cloned().unwrap_or_default();
        if observer_filter.is_some_and(|filter| filter != node) {
            continue;
        }
        let result = series
            .labels
            .get("result")
            .map(String::as_str)
            .unwrap_or("suspended");
        for (timestamp, value) in &series.values {
            let count = value.max(0.0).round() as u64;
            if count == 0 {
                continue;
            }
            let bucket = timestamp.floor() as u64 - step;
            let rollup = executed.entry(bucket).or_default();
            rollup.executed = rollup.executed.saturating_add(count);
            match result {
                "success" => rollup.successes = rollup.successes.saturating_add(count),
                "failure" => rollup.failures = rollup.failures.saturating_add(count),
                "unsupported" => rollup.unsupported = rollup.unsupported.saturating_add(count),
                _ => rollup.suspended = rollup.suspended.saturating_add(count),
            }
        }
    }
    let collect = |series: &[crate::prometheus_query::MatrixSeries],
                   target: &mut BTreeMap<(u64, String), f64>,
                   filter_observer: bool| {
        for series in series {
            let node = series.labels.get("node").cloned().unwrap_or_default();
            if filter_observer && observer_filter.is_some_and(|filter| filter != node) {
                continue;
            }
            for (timestamp, value) in &series.values {
                let bucket = timestamp.floor() as u64 - step;
                target.insert((bucket, node.clone()), *value);
            }
        }
    };
    collect(&expected_count_series, &mut expected_counts, false);
    collect(&expected_max_series, &mut expected_max, false);
    collect(&latency_count_series, &mut latency_counts, true);
    collect(&latency_sum_series, &mut latency_sums, true);
    collect(&latency_min_series, &mut latency_mins, true);
    collect(&latency_max_series, &mut latency_maxs, true);
    let latest_observed_at = observed_series
        .iter()
        .flat_map(|series| series.values.iter())
        .map(|(_, value)| value.max(0.0).round() as u64)
        .max();
    let bucket_count = last_bucket
        .saturating_sub(first_bucket)
        .saturating_div(seconds)
        .saturating_add(1);
    let visible_bucket_count = bucket_count.min(u64::try_from(limit).unwrap_or(u64::MAX));
    let visible_first_bucket = last_bucket.saturating_sub(
        visible_bucket_count
            .saturating_sub(1)
            .saturating_mul(seconds),
    );
    let mut bucket_start = visible_first_bucket;
    let mut missing_expected_snapshot = false;
    let mut points = Vec::new();
    while bucket_start <= last_bucket {
        let mut rollup = executed.remove(&bucket_start).unwrap_or_default();
        let bucket_end = bucket_start
            .saturating_add(seconds.saturating_sub(1))
            .min(end);
        let max_count = expected_counts
            .iter()
            .filter(|((bucket, _), _)| *bucket == bucket_start)
            .map(|(_, value)| value.max(0.0).round() as u64)
            .max()
            .unwrap_or(0);
        let max_expected = expected_max
            .iter()
            .filter(|((bucket, _), _)| *bucket == bucket_start)
            .map(|(_, value)| value.max(1.0).round() as u64)
            .max()
            .unwrap_or(0);
        let expected = if observer_filter.is_some() {
            max_count
        } else {
            max_count.saturating_mul(max_expected)
        };
        if expected == 0 {
            missing_expected_snapshot = true;
        }
        rollup.expected = expected.max(rollup.executed);
        let latency_count = latency_counts
            .iter()
            .filter(|((bucket, _), _)| *bucket == bucket_start)
            .map(|(_, value)| value.max(0.0).round() as u64)
            .sum::<u64>();
        if latency_count > 0 {
            rollup.latency_count = latency_count;
            rollup.latency_sum_ms = latency_sums
                .iter()
                .filter(|((bucket, _), _)| *bucket == bucket_start)
                .map(|(_, value)| value.max(0.0).round() as u64)
                .sum();
            rollup.latency_min_ms = latency_mins
                .iter()
                .filter(|((bucket, _), _)| *bucket == bucket_start)
                .map(|(_, value)| value.max(0.0).round() as u32)
                .min();
            rollup.latency_max_ms = latency_maxs
                .iter()
                .filter(|((bucket, _), _)| *bucket == bucket_start)
                .map(|(_, value)| value.max(0.0).round() as u32)
                .max();
        }
        points.push(HistoryPoint {
            start_unix_seconds: bucket_start,
            end_unix_seconds: bucket_end,
            availability_percent: rollup.availability_percent(),
            coverage_percent: rollup.coverage_percent(),
            rollup,
        });
        let Some(next) = bucket_start.checked_add(seconds) else {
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
    let quality = if truncated || missing_expected_snapshot || !gaps.is_empty() || points.is_empty()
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
            let start = request
                .url
                .query_pairs()
                .find(|(name, _)| name == "start")
                .and_then(|(_, value)| value.parse::<i64>().ok())
                .unwrap_or(0);
            let (labels, value) = if query.contains("xp_service_monitor_result") {
                (json!({"node": "node-a", "result": "success"}), "1")
            } else if query.contains("xp_service_monitor_expected_observers") {
                if query.starts_with("max_over_time") {
                    (json!({"node": "node-a"}), "2")
                } else {
                    (json!({"node": "node-a"}), "1")
                }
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
    }
}
