//! Prometheus-backed history BFF queries.
//!
//! Each retained view maps to a fixed query template; browsers never supply PromQL. The client is
//! configured locally per node, so this layer makes no assumption about where Prometheus runs.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use chrono::{DateTime, Timelike as _, Utc};

use super::{ApiError, AppState};
use crate::prometheus_query::{
    MatrixSeries, PROMETHEUS_QUERY_REJECTED_CODE, PROMETHEUS_UNAVAILABLE_CODE,
    PrometheusQueryClient, PrometheusQueryError,
};
use crate::resource_monitoring::{
    Capability, ResourceGap, ResourceHistoryResponse, ResourceRole, ResourceSeriesPoint,
};

use super::tcp_connections::{
    DeletedSubject, GapView, HistorySnapshot, HistoryWindow, RequestedResolution, SnapshotSeries,
};
use super::{
    AdminEndpointProbeHistoryNode, AdminEndpointProbeHistoryResponse,
    AdminEndpointProbeHistorySlot, compute_latency_p50_p95_ms, probe_status_for_counts,
};
use crate::node_history::{TrafficReport, TrafficSeriesPoint, TrafficSummary, TrafficWindow};
use crate::state::JsonSnapshotStore;
use crate::tcp_connection_history::{ConnectionClass, Point, Resolution};

mod node_history;
pub(crate) use node_history::node_history_snapshot;

const MAX_RESOURCE_POINTS: usize = 2_000;

pub(super) fn api_error(error: PrometheusQueryError) -> ApiError {
    match error {
        PrometheusQueryError::InvalidRequest(message) => ApiError::invalid_request(message),
        PrometheusQueryError::Unavailable(message) => ApiError::new(
            PROMETHEUS_UNAVAILABLE_CODE,
            StatusCode::SERVICE_UNAVAILABLE,
            message,
        ),
        PrometheusQueryError::Rejected(message)
        | PrometheusQueryError::InvalidResponse(message) => ApiError::new(
            PROMETHEUS_QUERY_REJECTED_CODE,
            StatusCode::BAD_GATEWAY,
            message,
        ),
    }
}

pub(super) fn client(state: &AppState) -> Option<&PrometheusQueryClient> {
    state.prometheus_query.as_deref()
}

pub(super) fn deleted_tcp_subjects(
    store: &JsonSnapshotStore,
    node_id: &str,
) -> Vec<DeletedSubject> {
    store
        .state()
        .deleted_endpoints
        .iter()
        .filter(|(_, record)| record.node_id == node_id)
        .map(|(endpoint_id, _)| DeletedSubject {
            class: ConnectionClass::Inbound.as_str().to_string(),
            subject: endpoint_id.clone(),
        })
        .collect()
}

fn label_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn series_values(series: &[MatrixSeries]) -> BTreeMap<i64, f64> {
    let mut values = BTreeMap::new();
    for series in series {
        for (timestamp, value) in &series.values {
            let timestamp = timestamp.floor() as i64;
            values.entry(timestamp).or_insert(*value);
        }
    }
    values
}

fn resolution_for(span_seconds: i64, requested: Option<&str>) -> &'static str {
    match requested {
        Some("1m") => "1m",
        Some("15m") => "15m",
        Some("1h") => "1h",
        _ => auto_resolution_for_span(span_seconds),
    }
}

fn auto_resolution_for_span(span_seconds: i64) -> &'static str {
    let max_points = MAX_RESOURCE_POINTS as i64;
    let points = |step: i64| {
        span_seconds
            .saturating_add(step - 1)
            .saturating_div(step)
            .saturating_add(1)
            <= max_points
    };
    if span_seconds <= 14 * 24 * 60 * 60 && points(60) {
        "1m"
    } else if span_seconds <= 104 * 24 * 60 * 60 && points(900) {
        "15m"
    } else {
        "1h"
    }
}

fn step_seconds(resolution: &str) -> u64 {
    match resolution {
        "1m" => 60,
        "15m" => 900,
        _ => 3_600,
    }
}

pub(super) struct ResourceHistoryRequest<'a> {
    pub cluster_id: &'a str,
    pub node_id: &'a str,
    pub metric: &'a str,
    pub role: Option<ResourceRole>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub resolution: Option<&'a str>,
    pub limit: usize,
}

pub(super) async fn resource_history(
    client: &PrometheusQueryClient,
    request: ResourceHistoryRequest<'_>,
) -> Result<ResourceHistoryResponse, ApiError> {
    let ResourceHistoryRequest {
        cluster_id,
        node_id,
        metric,
        role,
        from,
        to,
        resolution,
        limit,
    } = request;
    let now = Utc::now().timestamp().max(0);
    let end = to.unwrap_or(now);
    let default_window = client.max_window_seconds().min(90 * 24 * 60 * 60);
    let start = from.unwrap_or_else(|| end.saturating_sub(default_window));
    if start < 0 || start > end {
        return Err(ApiError::invalid_request(
            "resource history from must be before to",
        ));
    }
    if end.saturating_sub(start) > client.max_window_seconds() {
        return Err(ApiError::invalid_request(
            "resource history window exceeds configured maximum",
        ));
    }
    let resolution = resolution_for(end.saturating_sub(start), resolution);
    let step = step_seconds(resolution);
    let max_span = (MAX_RESOURCE_POINTS as i64 - 1).saturating_mul(step as i64);
    let query_start = start.max(end.saturating_sub(max_span));
    let truncated_by_budget = query_start > start;
    let aligned_start = (query_start + step as i64 - 1) / step as i64 * step as i64;
    let aligned_end = end.div_euclid(step as i64) * step as i64;
    if aligned_end < aligned_start {
        return Ok(empty_resource_history(metric, role, resolution));
    }
    let key = role
        .map(|role| format!("{}.{}", role.as_str(), metric))
        .unwrap_or_else(|| format!("domain.{metric}"));
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let metric_key = label_escape(&key);
    let window = format!("{step}s");
    let selector = format!("node=\"{node}\",cluster=\"{cluster}\",metric=\"{metric_key}\"");
    let value_query =
        format!("avg_over_time(xp_resource_minute{{{selector},stat=\"last\"}}[{window}])");
    let captured_query = format!(
        concat!(
            "avg_over_time(xp_resource_samples_captured{{",
            "node=\"{node}\",cluster=\"{cluster}\",metric=\"{metric}\"}}[{window}])"
        ),
        node = node,
        cluster = cluster,
        metric = metric_key.as_str(),
        window = window
    );
    let expected_query = format!(
        concat!(
            "avg_over_time(xp_resource_samples_expected{{",
            "node=\"{node}\",cluster=\"{cluster}\",metric=\"{metric}\"}}[{window}])"
        ),
        node = node,
        cluster = cluster,
        metric = metric_key.as_str(),
        window = window
    );
    let capability_query = format!("xp_resource_metric_capability{{{selector}}}");
    let up_query = format!("up{{node=\"{node}\",cluster=\"{cluster}\"}}");
    let overflow_query = format!(
        concat!(
            "max_over_time(xp_metrics_replay_overflow{{",
            "node=\"{node}\",cluster=\"{cluster}\",stream=\"resource\"}}[{window}])"
        ),
        node = node,
        cluster = cluster,
        window = window
    );
    let (values, captured, expected, capabilities, up, overflow) = tokio::join!(
        client.query_range(&value_query, aligned_start, aligned_end, step),
        client.query_range(&captured_query, aligned_start, aligned_end, step),
        client.query_range(&expected_query, aligned_start, aligned_end, step),
        client.query_range(&capability_query, aligned_start, aligned_end, step),
        client.query_range(&up_query, aligned_start, aligned_end, step),
        client.query_range(&overflow_query, aligned_start, aligned_end, step),
    );
    let values = series_values(&values.map_err(api_error)?);
    let captured = series_values(&captured.map_err(api_error)?);
    let expected = series_values(&expected.map_err(api_error)?);
    let capabilities = capability_values(&capabilities.map_err(api_error)?);
    let up = series_values(&up.map_err(api_error)?);
    let replay_overflow = series_values(&overflow.map_err(api_error)?)
        .values()
        .any(|value| *value >= 0.5);
    let first_known = values
        .keys()
        .chain(captured.keys())
        .chain(expected.keys())
        .chain(up.keys())
        .min()
        .copied();
    let mut points = Vec::new();
    let mut gaps: Vec<ResourceGap> = Vec::new();
    let mut timestamp = aligned_start;
    while timestamp <= aligned_end {
        if timestamp >= start {
            let observed = values.get(&timestamp).copied();
            let expected_samples = expected.get(&timestamp).copied().unwrap_or(0.0);
            let captured_samples = captured.get(&timestamp).copied().unwrap_or(0.0);
            let up_value = up.get(&timestamp).copied();
            let quality_gap = expected_samples > 0.0 && captured_samples < expected_samples;
            if let Some(value) = observed {
                if let Some(observed_at) = DateTime::<Utc>::from_timestamp(timestamp, 0) {
                    points.push(ResourceSeriesPoint {
                        observed_at: observed_at.to_rfc3339(),
                        value: Some(value),
                        capability: capabilities
                            .get(&timestamp)
                            .copied()
                            .unwrap_or(Capability::Supported),
                    });
                }
                if quality_gap {
                    push_gap(&mut gaps, timestamp, step as i64, "resource_capture_gap");
                }
            } else if expected_samples > 0.0 || captured_samples > 0.0 {
                push_gap(&mut gaps, timestamp, step as i64, "resource_no_sample");
            } else if up_value.is_some_and(|value| value < 0.5) {
                push_gap(&mut gaps, timestamp, step as i64, "prometheus_scrape_gap");
            } else if first_known.is_some_and(|first| timestamp >= first) {
                let reason = if up_value.is_none() {
                    "prometheus_target_absent"
                } else {
                    "resource_no_sample"
                };
                push_gap(&mut gaps, timestamp, step as i64, reason);
            }
        }
        timestamp = timestamp.saturating_add(step as i64);
    }
    let mut truncated = truncated_by_budget;
    truncated |= aligned_start > start;
    if points.len() > limit {
        points.drain(..points.len() - limit);
        truncated = true;
    }
    if let Some(visible_start) = points
        .first()
        .and_then(|point| point.observed_at.parse::<DateTime<Utc>>().ok())
        .map(|time| time.timestamp())
    {
        gaps.retain(|gap| gap.to_bucket_start_unix_seconds >= visible_start);
    }
    let watermark = points
        .last()
        .and_then(|point| point.observed_at.parse::<DateTime<Utc>>().ok())
        .map(|time| time.timestamp());
    let coverage = points
        .first()
        .and_then(|point| point.observed_at.parse::<DateTime<Utc>>().ok())
        .zip(
            points
                .last()
                .and_then(|point| point.observed_at.parse::<DateTime<Utc>>().ok()),
        )
        .map(|(from, to)| (from.timestamp(), to.timestamp()));
    Ok(ResourceHistoryResponse {
        metric: metric.to_string(),
        role,
        resolution: resolution.to_string(),
        quality: if !gaps.is_empty() || points.is_empty() || replay_overflow {
            "partial".to_string()
        } else {
            "complete".to_string()
        },
        coverage,
        watermark,
        gaps,
        freshness_seconds: watermark.map(|watermark| now.saturating_sub(watermark)),
        truncated,
        points,
    })
}

fn capability_values(series: &[MatrixSeries]) -> BTreeMap<i64, Capability> {
    let mut values = BTreeMap::new();
    for series in series {
        let capability = match series.labels.get("capability").map(String::as_str) {
            Some("partial") => Capability::Partial,
            Some("unsupported") => Capability::Unsupported,
            _ => Capability::Supported,
        };
        for (timestamp, value) in &series.values {
            if *value >= 0.5 {
                values.insert(timestamp.floor() as i64, capability);
            }
        }
    }
    values
}

fn push_gap(gaps: &mut Vec<ResourceGap>, bucket: i64, step: i64, reason_code: &str) {
    if let Some(last) = gaps.last_mut()
        && last.reason_code == reason_code
        && last.to_bucket_start_unix_seconds.saturating_add(step) >= bucket
    {
        last.to_bucket_start_unix_seconds = last.to_bucket_start_unix_seconds.max(bucket);
        return;
    }
    gaps.push(ResourceGap {
        from_bucket_start_unix_seconds: bucket,
        to_bucket_start_unix_seconds: bucket,
        reason_code: reason_code.to_string(),
    });
}

fn empty_resource_history(
    metric: &str,
    role: Option<ResourceRole>,
    resolution: &str,
) -> ResourceHistoryResponse {
    ResourceHistoryResponse {
        metric: metric.to_string(),
        role,
        resolution: resolution.to_string(),
        quality: "partial".to_string(),
        coverage: None,
        watermark: None,
        gaps: Vec::new(),
        freshness_seconds: None,
        truncated: false,
        points: Vec::new(),
    }
}

pub(super) fn series_by_label(
    series: &[MatrixSeries],
    label: &str,
) -> BTreeMap<String, BTreeMap<i64, f64>> {
    let mut out = BTreeMap::new();
    for series in series {
        let key = series.labels.get(label).cloned().unwrap_or_default();
        let entry = out.entry(key).or_insert_with(BTreeMap::new);
        for (timestamp, value) in &series.values {
            entry.insert(timestamp.floor() as i64, *value);
        }
    }
    out
}

pub(super) async fn tcp_connection_history(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
    window: HistoryWindow,
    requested_resolution: RequestedResolution,
    class_filter: &[String],
) -> Result<HistorySnapshot, ApiError> {
    let now = Utc::now().timestamp().max(0);
    let end = now;
    let start = end.saturating_sub(window.duration().num_seconds().max(0));
    let resolved = requested_resolution.resolve(window);
    let step: i64 = match resolved {
        None => 60,
        Some(Resolution::FiveMinute) => 300,
        Some(Resolution::Daily) => 86_400,
    };
    let max_span = (crate::prometheus_query::MAX_QUERY_POINTS as i64 - 1).saturating_mul(step);
    let query_start = start.max(end.saturating_sub(max_span));
    let truncated_by_budget = query_start > start;
    let aligned_start = (query_start + step - 1) / step * step;
    let aligned_end = end / step * step;
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let selector = format!("node=\"{node}\",cluster=\"{cluster}\"");
    let range = format!("{step}s");
    let total_min_query =
        format!("min_over_time(xp_tcp_connections{{{selector}}}[{range}] offset 1s)");
    let total_avg_query =
        format!("avg_over_time(xp_tcp_connections{{{selector}}}[{range}] offset 1s)");
    let total_max_query =
        format!("max_over_time(xp_tcp_connections{{{selector}}}[{range}] offset 1s)");
    let total_count_query =
        format!("count_over_time(xp_tcp_connections{{{selector}}}[{range}] offset 1s)");
    let total_truncated_query =
        format!("max_over_time(xp_tcp_connections_truncated{{{selector}}}[{range}] offset 1s)");
    let total_partial_query =
        format!("max_over_time(xp_tcp_connections_partial{{{selector}}}[{range}] offset 1s)");
    let class_min_query =
        format!("min_over_time(xp_tcp_connections_class{{{selector}}}[{range}] offset 1s)");
    let class_avg_query =
        format!("avg_over_time(xp_tcp_connections_class{{{selector}}}[{range}] offset 1s)");
    let class_max_query =
        format!("max_over_time(xp_tcp_connections_class{{{selector}}}[{range}] offset 1s)");
    let class_count_query =
        format!("count_over_time(xp_tcp_connections_class{{{selector}}}[{range}] offset 1s)");
    let eval_start = aligned_start.saturating_add(step);
    let eval_end = aligned_end.saturating_add(step);
    if aligned_end < aligned_start {
        return Ok(HistorySnapshot {
            window: window.as_str().to_string(),
            resolution: match resolved {
                None => "1m".to_string(),
                Some(Resolution::FiveMinute) => "5m".to_string(),
                Some(Resolution::Daily) => "daily".to_string(),
            },
            window_start: DateTime::<Utc>::from_timestamp(aligned_start, 0)
                .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
            window_end: DateTime::<Utc>::from_timestamp(aligned_end, 0)
                .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
            quality: "partial".to_string(),
            reasons: vec!["empty_window".to_string()],
            gaps: Vec::new(),
            deleted_subjects: Vec::new(),
            subjects_truncated: false,
            subjects_omitted: true,
            watermark: None,
            total: Vec::new(),
            classes: Vec::new(),
            subjects: Vec::new(),
        });
    }
    let (
        total_min,
        total_avg,
        total_max,
        total_count,
        total_truncated,
        total_partial,
        class_min,
        class_avg,
        class_max,
        class_count,
    ) = tokio::join!(
        client.query_range(&total_min_query, eval_start, eval_end, step as u64),
        client.query_range(&total_avg_query, eval_start, eval_end, step as u64),
        client.query_range(&total_max_query, eval_start, eval_end, step as u64),
        client.query_range(&total_count_query, eval_start, eval_end, step as u64),
        client.query_range(&total_truncated_query, eval_start, eval_end, step as u64),
        client.query_range(&total_partial_query, eval_start, eval_end, step as u64),
        client.query_range(&class_min_query, eval_start, eval_end, step as u64),
        client.query_range(&class_avg_query, eval_start, eval_end, step as u64),
        client.query_range(&class_max_query, eval_start, eval_end, step as u64),
        client.query_range(&class_count_query, eval_start, eval_end, step as u64),
    );
    let total_min = series_values(&total_min.map_err(api_error)?);
    let total_avg = series_values(&total_avg.map_err(api_error)?);
    let total_max = series_values(&total_max.map_err(api_error)?);
    let total_count = series_values(&total_count.map_err(api_error)?);
    let total_truncated = series_values(&total_truncated.map_err(api_error)?);
    let total_partial = series_values(&total_partial.map_err(api_error)?);
    let class_min = series_by_label(&class_min.map_err(api_error)?, "class");
    let class_avg = series_by_label(&class_avg.map_err(api_error)?, "class");
    let class_max = series_by_label(&class_max.map_err(api_error)?, "class");
    let class_count = series_by_label(&class_count.map_err(api_error)?, "class");
    let expected_samples = (step / 60).max(1) as u32;
    let mut total = Vec::new();
    let mut gaps = Vec::new();
    let mut first_data: Option<i64> = None;
    let mut bucket_start = aligned_start;
    while bucket_start <= aligned_end {
        let evaluation = bucket_start + step;
        let count = total_count.get(&evaluation).copied().unwrap_or(0.0);
        let samples_actual = count.max(0.0).round() as u32;
        let has_data = samples_actual > 0
            || total_min.contains_key(&evaluation)
            || total_avg.contains_key(&evaluation)
            || total_max.contains_key(&evaluation);
        if has_data {
            first_data.get_or_insert(bucket_start);
            let min = total_min
                .get(&evaluation)
                .copied()
                .unwrap_or(0.0)
                .max(0.0)
                .round() as u32;
            let avg = total_avg.get(&evaluation).copied().unwrap_or(0.0).max(0.0);
            let max = total_max
                .get(&evaluation)
                .copied()
                .unwrap_or(0.0)
                .max(0.0)
                .round() as u32;
            let truncated = total_truncated
                .get(&evaluation)
                .is_some_and(|value| *value >= 0.5);
            let partial = total_partial
                .get(&evaluation)
                .is_some_and(|value| *value >= 0.5)
                || samples_actual < expected_samples;
            total.push(Point {
                bucket_start: DateTime::<Utc>::from_timestamp(bucket_start, 0)
                    .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
                min,
                avg,
                max,
                samples_expected: expected_samples,
                samples_actual,
                truncated,
                partial,
            });
        } else if first_data.is_some() {
            gaps.push(GapView {
                start: rfc3339(bucket_start),
                end: rfc3339(bucket_start.saturating_add(step - 1)),
                reason: "missing_samples".to_string(),
            });
        }
        bucket_start = bucket_start.saturating_add(step);
    }
    let class_value = |series: Option<&BTreeMap<i64, f64>>, evaluation: i64| {
        series
            .and_then(|values| values.get(&evaluation).copied())
            .unwrap_or(0.0)
            .max(0.0)
    };
    let mut classes = Vec::new();
    for class in class_min.keys() {
        let Some(parsed) = ConnectionClass::parse(class) else {
            continue;
        };
        if !class_filter.is_empty() && !class_filter.iter().any(|filter| filter == parsed.as_str())
        {
            continue;
        }
        let mut points = Vec::new();
        let mut bucket_start = aligned_start;
        while bucket_start <= aligned_end {
            let evaluation = bucket_start + step;
            let samples_actual = class_value(class_count.get(class), evaluation).round() as u32;
            if samples_actual > 0
                || class_min
                    .get(class)
                    .is_some_and(|values| values.contains_key(&evaluation))
            {
                points.push(Point {
                    bucket_start: DateTime::<Utc>::from_timestamp(bucket_start, 0)
                        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
                    min: class_value(class_min.get(class), evaluation).round() as u32,
                    avg: class_value(class_avg.get(class), evaluation),
                    max: class_value(class_max.get(class), evaluation).round() as u32,
                    samples_expected: expected_samples,
                    samples_actual,
                    truncated: false,
                    partial: samples_actual < expected_samples,
                });
            }
            bucket_start = bucket_start.saturating_add(step);
        }
        classes.push(SnapshotSeries {
            class: parsed.as_str().to_string(),
            approximate: resolved == Some(Resolution::Daily),
            points,
        });
    }
    let watermark = total.last().map(|point| point.bucket_start.to_rfc3339());
    let partial_points = total.iter().any(|point| point.partial || point.truncated);
    let quality = if total.is_empty() || partial_points || truncated_by_budget || !gaps.is_empty() {
        "partial"
    } else {
        "complete"
    };
    let mut reasons = Vec::new();
    if truncated_by_budget {
        reasons.push("window_truncated".to_string());
    }
    if partial_points {
        reasons.push("partial_samples".to_string());
    }
    if !gaps.is_empty() {
        reasons.push("missing_samples".to_string());
    }
    let window_start = DateTime::<Utc>::from_timestamp(aligned_start, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());
    let window_end = DateTime::<Utc>::from_timestamp(aligned_end, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());
    Ok(HistorySnapshot {
        window: window.as_str().to_string(),
        resolution: match resolved {
            None => "1m".to_string(),
            Some(Resolution::FiveMinute) => "5m".to_string(),
            Some(Resolution::Daily) => "daily".to_string(),
        },
        window_start,
        window_end,
        quality: quality.to_string(),
        reasons,
        gaps,
        deleted_subjects: Vec::new(),
        subjects_truncated: false,
        subjects_omitted: true,
        watermark,
        total,
        classes,
        subjects: Vec::new(),
    })
}

fn rfc3339(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp(timestamp, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap())
        .to_rfc3339()
}

fn metric_value(series: &[MatrixSeries]) -> Option<f64> {
    series
        .iter()
        .filter_map(|series| series.values.last().map(|(_, value)| *value))
        .next_back()
}

pub(super) async fn traffic_report(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
    window: TrafficWindow,
) -> Result<TrafficReport, ApiError> {
    let now = Utc::now().timestamp().max(0);
    let end = now;
    let (start, step, daily) = match window {
        TrafficWindow::Hours24 => (end.saturating_sub(24 * 60 * 60), 300_u64, false),
        TrafficWindow::Days31 => (end.saturating_sub(31 * 24 * 60 * 60), 86_400_u64, true),
    };
    let aligned_start = (start + step as i64 - 1) / step as i64 * step as i64;
    let aligned_end = end / step as i64 * step as i64;
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let selector = format!("node=\"{node}\",cluster=\"{cluster}\"");
    let (uplink_query, downlink_query, complete_query, eval_start, eval_end, shift) = if daily {
        (
            format!("sum_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[1d] offset 1s)"),
            format!("sum_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[1d] offset 1s)"),
            format!("min_over_time(xp_traffic_bucket_complete{{{selector}}}[1d] offset 1s)"),
            aligned_start.saturating_add(step as i64),
            aligned_end.saturating_add(step as i64),
            -(step as i64),
        )
    } else {
        (
            format!("xp_traffic_uplink_bytes_delta{{{selector}}}"),
            format!("xp_traffic_downlink_bytes_delta{{{selector}}}"),
            format!("xp_traffic_bucket_complete{{{selector}}}"),
            aligned_start,
            aligned_end,
            0,
        )
    };
    let cycle_uplink_query = format!("xp_traffic_cycle_uplink_bytes_total{{{selector}}}");
    let cycle_downlink_query = format!("xp_traffic_cycle_downlink_bytes_total{{{selector}}}");
    let cycle_complete_query = format!("xp_traffic_cycle_complete{{{selector}}}");
    let last_sample_query = format!("xp_traffic_last_sample_timestamp_seconds{{{selector}}}");
    let cycle_start_query = format!("xp_traffic_cycle_start_timestamp_seconds{{{selector}}}");
    let cycle_end_query = format!("xp_traffic_cycle_end_timestamp_seconds{{{selector}}}");
    let tracking_since_query =
        format!("xp_traffic_cycle_tracking_since_timestamp_seconds{{{selector}}}");
    let (up, down, done, cup, cdown, cdone, last, cstart, cend, ctracking) = tokio::join!(
        client.query_range(&uplink_query, eval_start, eval_end, step),
        client.query_range(&downlink_query, eval_start, eval_end, step),
        client.query_range(&complete_query, eval_start, eval_end, step),
        client.query_range(&cycle_uplink_query, now, now, 60),
        client.query_range(&cycle_downlink_query, now, now, 60),
        client.query_range(&cycle_complete_query, now, now, 60),
        client.query_range(&last_sample_query, now, now, 60),
        client.query_range(&cycle_start_query, now, now, 60),
        client.query_range(&cycle_end_query, now, now, 60),
        client.query_range(&tracking_since_query, now, now, 60),
    );
    let shift_values = |series: Result<Vec<MatrixSeries>, PrometheusQueryError>| {
        let mut values = series_values(&series.map_err(api_error)?);
        if shift != 0 {
            values = values
                .into_iter()
                .map(|(timestamp, value)| (timestamp.saturating_add(shift), value))
                .collect();
        }
        Ok::<_, ApiError>(values)
    };
    let uplink = shift_values(up)?;
    let downlink = shift_values(down)?;
    let complete = shift_values(done)?;
    let expected_buckets = usize::try_from(
        aligned_end
            .saturating_sub(aligned_start)
            .saturating_div(step as i64)
            .saturating_add(1),
    )
    .unwrap_or(usize::MAX);
    let mut current = Vec::new();
    let mut partial = false;
    let mut timestamp = aligned_start;
    while timestamp <= aligned_end {
        let up = uplink
            .get(&timestamp)
            .copied()
            .filter(|value| *value >= 0.0)
            .map(|value| value.round() as u64);
        let down = downlink
            .get(&timestamp)
            .copied()
            .filter(|value| *value >= 0.0)
            .map(|value| value.round() as u64);
        let bucket_complete = complete.get(&timestamp).is_some_and(|value| *value >= 0.5);
        if up.is_none() && down.is_none() && !complete.contains_key(&timestamp) {
            partial = true;
            timestamp = timestamp.saturating_add(step as i64);
            continue;
        }
        if up.is_none() || down.is_none() || !bucket_complete {
            partial = true;
        }
        let total = up.zip(down).map(|(up, down)| up.saturating_add(down));
        let start_at = rfc3339(timestamp);
        let end_at = rfc3339(timestamp.saturating_add(step as i64));
        let is_current_day = daily && start_at[..10] == rfc3339(now)[..10];
        current.push(TrafficSeriesPoint {
            start_at,
            end_at,
            uplink_bytes: up,
            downlink_bytes: down,
            total_bytes: total,
            complete: bucket_complete,
            is_current_day,
        });
        timestamp = timestamp.saturating_add(step as i64);
    }
    if current.len() < expected_buckets {
        partial = true;
    }
    let cycle_up = metric_value(&cup.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_down = metric_value(&cdown.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_complete = metric_value(&cdone.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let cycle_start_at =
        metric_value(&cstart.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let cycle_end_at =
        metric_value(&cend.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let tracking_since =
        metric_value(&ctracking.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let sum_up = current
        .iter()
        .filter_map(|point| point.uplink_bytes)
        .sum::<u64>();
    let sum_down = current
        .iter()
        .filter_map(|point| point.downlink_bytes)
        .sum::<u64>();
    let has_cycle = cycle_up.is_some() && cycle_down.is_some();
    let uplink_total = cycle_up.unwrap_or(sum_up);
    let downlink_total = cycle_down.unwrap_or(sum_down);
    let last_sample_at =
        metric_value(&last.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    if !has_cycle {
        partial = true;
    }
    let (mode, summary_start, summary_end, summary_tracking) = if has_cycle {
        (
            "cycle".to_string(),
            cycle_start_at,
            cycle_end_at,
            tracking_since,
        )
    } else {
        (
            "rolling_30d".to_string(),
            Some(rfc3339(aligned_start)),
            Some(rfc3339(aligned_end.saturating_add(step as i64))),
            current.first().map(|point| point.start_at.clone()),
        )
    };
    Ok(TrafficReport {
        window: window.as_str().to_string(),
        window_start_at: rfc3339(aligned_start),
        window_end_at: rfc3339(aligned_end),
        timezone: "UTC".to_string(),
        summary: TrafficSummary {
            mode,
            cycle_start_at: summary_start,
            cycle_end_at: summary_end,
            uplink_bytes: uplink_total,
            downlink_bytes: downlink_total,
            total_bytes: uplink_total.saturating_add(downlink_total),
            complete: if has_cycle {
                cycle_complete && !partial
            } else {
                !partial
            },
            tracking_since: summary_tracking,
        },
        current,
        reference: None,
        partial,
        sampling: None,
        last_sample_at,
        warnings: Vec::new(),
    })
}

fn hour_key_for(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp(timestamp, 0)
        .map(crate::endpoint_probe::format_hour_key)
        .unwrap_or_default()
}

struct ProbeSample {
    node_id: String,
    ok: bool,
    skipped: bool,
    latency_ms: Option<u32>,
    checked_at: String,
}

pub(super) async fn endpoint_probe_history(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    endpoint_id: &str,
    hours: usize,
    now: DateTime<Utc>,
    participants: &BTreeMap<String, usize>,
) -> Result<AdminEndpointProbeHistoryResponse, ApiError> {
    let now_hour = now
        .with_minute(0)
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .unwrap_or(now);
    let start = (now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64)).timestamp();
    let end = now_hour.timestamp();
    let cluster = label_escape(cluster_id);
    let endpoint = label_escape(endpoint_id);
    let selector = format!("endpoint_id=\"{endpoint}\",cluster=\"{cluster}\"");
    let success_query = format!("xp_endpoint_probe_success{{{selector}}}");
    let skipped_query = format!("xp_endpoint_probe_skipped{{{selector}}}");
    let latency_query = format!("xp_endpoint_probe_latency_ms{{{selector}}}");
    let checked_query = format!("xp_endpoint_probe_checked_timestamp_seconds{{{selector}}}");
    let (success, skipped, latency, checked) = tokio::join!(
        client.query_range(&success_query, start, end, 60),
        client.query_range(&skipped_query, start, end, 60),
        client.query_range(&latency_query, start, end, 60),
        client.query_range(&checked_query, start, end, 60),
    );
    let success = series_by_label(&success.map_err(api_error)?, "node");
    let skipped = series_by_label(&skipped.map_err(api_error)?, "node");
    let latency = series_by_label(&latency.map_err(api_error)?, "node");
    let checked = series_by_label(&checked.map_err(api_error)?, "node");
    let mut samples_by_hour: BTreeMap<String, Vec<ProbeSample>> = BTreeMap::new();
    for (node_id, values) in &checked {
        let mut seen = BTreeMap::<i64, f64>::new();
        for (evaluation, checked_at) in values {
            if *checked_at > 0.0 {
                seen.insert(evaluation.div_euclid(60) * 60, *checked_at);
            }
        }
        for (evaluation, checked_at) in seen {
            let checked_unix = checked_at.round() as i64;
            let hour = hour_key_for(checked_unix);
            let ok = success
                .get(node_id)
                .and_then(|values| values.get(&evaluation))
                .is_some_and(|value| *value >= 0.5);
            let is_skipped = skipped
                .get(node_id)
                .and_then(|values| values.get(&evaluation))
                .is_some_and(|value| *value >= 0.5);
            let latency_ms = latency
                .get(node_id)
                .and_then(|values| values.get(&evaluation))
                .map(|value| value.max(0.0).round() as u32);
            let entry = samples_by_hour.entry(hour).or_default();
            if entry.iter().any(|sample| {
                sample.node_id == *node_id && sample.checked_at == rfc3339(checked_unix)
            }) {
                continue;
            }
            entry.push(ProbeSample {
                node_id: node_id.clone(),
                ok,
                skipped: is_skipped,
                latency_ms,
                checked_at: rfc3339(checked_unix),
            });
        }
    }
    let mut slots = Vec::with_capacity(hours);
    for index in 0..hours {
        let hour_dt = now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64)
            + chrono::Duration::hours(index as i64);
        let hour = crate::endpoint_probe::format_hour_key(hour_dt);
        let participating_nodes = participants.get(&hour).copied().unwrap_or(0);
        let mut entries = samples_by_hour.remove(&hour).unwrap_or_default();
        entries.sort_by(|left, right| left.node_id.cmp(&right.node_id));
        let mut by_node = Vec::with_capacity(entries.len());
        for sample in &entries {
            by_node.push(AdminEndpointProbeHistoryNode {
                node_id: sample.node_id.clone(),
                ok: sample.ok,
                skipped: sample.skipped,
                checked_at: sample.checked_at.clone(),
                latency_ms: sample.latency_ms,
                target_id: None,
                target_url: None,
                error: None,
                config_hash: String::new(),
            });
        }
        let sample_count = by_node.len();
        let skipped_count = by_node.iter().filter(|sample| sample.skipped).count();
        let tested_count = sample_count.saturating_sub(skipped_count);
        let ok_count = by_node
            .iter()
            .filter(|sample| sample.ok && !sample.skipped)
            .count();
        let (p50, p95) = compute_latency_p50_p95_ms(
            by_node
                .iter()
                .filter(|sample| sample.ok && !sample.skipped)
                .filter_map(|sample| sample.latency_ms),
        );
        let status =
            probe_status_for_counts(participating_nodes, sample_count, ok_count, skipped_count);
        slots.push(AdminEndpointProbeHistorySlot {
            hour,
            status,
            participating_nodes,
            ok_count,
            sample_count,
            skipped_count,
            tested_count,
            latency_ms_p50: p50,
            latency_ms_p95: p95,
            by_node,
        });
    }
    let participating_nodes = slots
        .last()
        .map(|slot| slot.participating_nodes)
        .unwrap_or(0);
    Ok(AdminEndpointProbeHistoryResponse {
        endpoint_id: endpoint_id.to_string(),
        participating_nodes,
        expected_nodes: participating_nodes,
        slots,
    })
}
