//! Prometheus-backed history BFF queries.
//!
//! Each retained view maps to a fixed query template; browsers never supply PromQL. The client is
//! configured locally per node, so this layer makes no assumption about where Prometheus runs.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};

use super::{ApiError, AppState};
use crate::prometheus_query::{
    MatrixSeries, PROMETHEUS_QUERY_REJECTED_CODE, PROMETHEUS_UNAVAILABLE_CODE,
    PrometheusQueryClient, PrometheusQueryError,
};
use crate::resource_monitoring::{
    Capability, ResourceGap, ResourceHistoryResponse, ResourceRole, ResourceSeriesPoint,
};

use super::tcp_connections::{
    GapView, HistorySnapshot, HistoryWindow, RequestedResolution, SnapshotSeries,
};
use crate::tcp_connection_history::{ConnectionClass, Point, Resolution};

mod endpoint_probe;
mod node_history;
mod traffic;
pub(crate) use endpoint_probe::endpoint_probe_history;
pub(crate) use node_history::node_history_snapshot;
pub(crate) use traffic::traffic_report;
#[cfg(test)]
pub(crate) use traffic::traffic_report_at;
use traffic::{fetch_current_day_traffic, fetch_traffic_window, merge_traffic_data};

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

fn resource_metric_query_labels(
    role: Option<ResourceRole>,
    metric: &str,
) -> (String, Option<String>) {
    if role.is_none()
        && let Some(rest) = metric.strip_prefix("filesystem.")
        && let Some((mount, field)) = rest.rsplit_once('.')
    {
        return (
            format!("filesystem.{field}"),
            Some(crate::metrics_publication::mount_label(mount).into_owned()),
        );
    }
    let key = role
        .map(|role| format!("{}.{}", role.as_str(), metric))
        .unwrap_or_else(|| format!("domain.{metric}"));
    (key, None)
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
    let requested_resolution = resolution;
    let resolution = resolution_for(end.saturating_sub(start), resolution);
    let step = step_seconds(resolution);
    if requested_resolution.is_some_and(|value| matches!(value, "1m" | "15m" | "1h")) {
        let point_count = end
            .saturating_sub(start)
            .saturating_div(step as i64)
            .saturating_add(1);
        if point_count > MAX_RESOURCE_POINTS as i64 {
            return Err(ApiError::invalid_request(
                "resource history resolution exceeds the point budget",
            ));
        }
    }
    let query_start = start;
    let aligned_start = align_up_step(query_start, step as i64)
        .ok_or_else(|| ApiError::invalid_request("resource history timestamp is out of range"))?;
    if end < step as i64 {
        return Ok(empty_resource_history(metric, role, resolution));
    }
    let live_query = to.is_none() || end >= now.saturating_sub(step as i64);
    let settle_steps = if live_query { 2 } else { 1 };
    let aligned_end = end
        .saturating_sub(step as i64 * settle_steps)
        .div_euclid(step as i64)
        * step as i64;
    if aligned_end < aligned_start {
        return Ok(empty_resource_history(metric, role, resolution));
    }
    let (metric_label, mount_label) = resource_metric_query_labels(role, metric);
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let metric_key = label_escape(&metric_label);
    let window = format!("{step}s");
    let base_selector = format!("node=\"{node}\",cluster=\"{cluster}\"");
    let mount_selector = mount_label
        .as_deref()
        .map(|mount| format!(",mount=\"{}\"", label_escape(mount)))
        .unwrap_or_default();
    let selector = format!("{base_selector},metric=\"{metric_key}\"{mount_selector}");
    let value_query = format!(
        "avg_over_time(xp_resource_minute{{{selector},stat=\"last\"}}[{window}] offset 1s)"
    );
    let captured_query =
        format!("avg_over_time(xp_resource_samples_captured{{{selector}}}[{window}] offset 1s)");
    let expected_query =
        format!("avg_over_time(xp_resource_samples_expected{{{selector}}}[{window}] offset 1s)");
    let capability_query =
        format!("max_over_time(xp_resource_metric_capability{{{selector}}}[{window}] offset 1s)");
    let up_query = format!(
        "min_over_time(up{{{base_selector},metrics_path=\"/api/metrics\"}}[{window}] offset 1s)"
    );
    let overflow_query = format!(
        concat!(
            "max_over_time(xp_metrics_replay_overflow{{",
            "{base_selector},stream=\"resource\"}}[{window}] offset 1s)"
        ),
        base_selector = base_selector,
        window = window
    );
    let eval_start = aligned_start
        .checked_add(step as i64)
        .ok_or_else(|| ApiError::invalid_request("resource history timestamp is out of range"))?;
    let eval_end = aligned_end
        .checked_add(step as i64)
        .ok_or_else(|| ApiError::invalid_request("resource history timestamp is out of range"))?;
    let (values, captured, expected, capabilities, up, overflow) = tokio::join!(
        query_range_chunked(client, &value_query, eval_start, eval_end, step),
        query_range_chunked(client, &captured_query, eval_start, eval_end, step),
        query_range_chunked(client, &expected_query, eval_start, eval_end, step),
        query_range_chunked(client, &capability_query, eval_start, eval_end, step),
        query_range_chunked(client, &up_query, eval_start, eval_end, step),
        query_range_chunked(client, &overflow_query, eval_start, eval_end, step),
    );
    let shift = -(step as i64);
    let values = shift_series_values(&values?, shift);
    let captured = shift_series_values(&captured?, shift);
    let expected = shift_series_values(&expected?, shift);
    let capabilities = capability_values(&capabilities?, shift);
    let up = shift_series_values(&up?, shift);
    let replay_overflow = shift_series_values(&overflow?, shift)
        .values()
        .any(|value| *value >= 0.5);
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
            let scrape_gap = up_value.is_some_and(|value| value < 0.5);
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
            }
            if scrape_gap {
                push_gap(&mut gaps, timestamp, step as i64, "prometheus_scrape_gap");
            } else if observed.is_none() && (expected_samples > 0.0 || captured_samples > 0.0) {
                push_gap(&mut gaps, timestamp, step as i64, "resource_no_sample");
            } else if observed.is_none() {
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
    let mut truncated = false;
    if points.len() > limit {
        points.drain(..points.len() - limit);
        truncated = true;
    }
    if truncated
        && let Some(visible_start) = points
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
        quality: if !gaps.is_empty() || points.is_empty() || replay_overflow || truncated {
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

fn shift_series_values(series: &[MatrixSeries], shift: i64) -> BTreeMap<i64, f64> {
    series_values(series)
        .into_iter()
        .map(|(timestamp, value)| (timestamp.saturating_add(shift), value))
        .collect()
}

async fn query_range_chunked(
    client: &PrometheusQueryClient,
    query: &str,
    start: i64,
    end: i64,
    step: u64,
) -> Result<Vec<MatrixSeries>, ApiError> {
    let max_points = crate::prometheus_query::MAX_QUERY_POINTS as i64;
    let max_span = (max_points - 1).saturating_mul(step as i64);
    let mut out = Vec::new();
    let mut cursor = start;
    while cursor <= end {
        let chunk_end = cursor.saturating_add(max_span).min(end);
        let mut series = client
            .query_range(query, cursor, chunk_end, step)
            .await
            .map_err(api_error)?;
        out.append(&mut series);
        let Some(next) = chunk_end.checked_add(step as i64) else {
            break;
        };
        cursor = next;
    }
    Ok(out)
}

fn capability_values(series: &[MatrixSeries], shift: i64) -> BTreeMap<i64, Capability> {
    let mut values = BTreeMap::new();
    for series in series {
        let capability = match series.labels.get("capability").map(String::as_str) {
            Some("partial") => Capability::Partial,
            Some("unsupported") => Capability::Unsupported,
            _ => Capability::Supported,
        };
        for (timestamp, value) in &series.values {
            if *value >= 0.5 {
                let timestamp = (timestamp.floor() as i64).saturating_add(shift);
                values
                    .entry(timestamp)
                    .and_modify(|current: &mut Capability| *current = (*current).max(capability))
                    .or_insert(capability);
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
    let max_window = client.max_window_seconds();
    let query_start = start.max(end.saturating_sub(max_window));
    let truncated_by_budget = query_start > start;
    let aligned_start = align_up_step(query_start, step).unwrap_or(query_start);
    let aligned_end = if now >= step.saturating_mul(2) {
        (now - step.saturating_mul(2)).div_euclid(step) * step
    } else {
        -1
    };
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
        let empty_end = aligned_start.max(aligned_end);
        return Ok(HistorySnapshot {
            window: window.as_str().to_string(),
            resolution: match resolved {
                None => "1m".to_string(),
                Some(Resolution::FiveMinute) => "5m".to_string(),
                Some(Resolution::Daily) => "daily".to_string(),
            },
            window_start: DateTime::<Utc>::from_timestamp(aligned_start, 0)
                .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
            window_end: DateTime::<Utc>::from_timestamp(empty_end, 0)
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
        query_range_chunked(client, &total_min_query, eval_start, eval_end, step as u64),
        query_range_chunked(client, &total_avg_query, eval_start, eval_end, step as u64),
        query_range_chunked(client, &total_max_query, eval_start, eval_end, step as u64),
        query_range_chunked(
            client,
            &total_count_query,
            eval_start,
            eval_end,
            step as u64
        ),
        query_range_chunked(
            client,
            &total_truncated_query,
            eval_start,
            eval_end,
            step as u64
        ),
        query_range_chunked(
            client,
            &total_partial_query,
            eval_start,
            eval_end,
            step as u64
        ),
        query_range_chunked(client, &class_min_query, eval_start, eval_end, step as u64),
        query_range_chunked(client, &class_avg_query, eval_start, eval_end, step as u64),
        query_range_chunked(client, &class_max_query, eval_start, eval_end, step as u64),
        query_range_chunked(
            client,
            &class_count_query,
            eval_start,
            eval_end,
            step as u64
        ),
    );
    let total_min = series_values(&total_min?);
    let total_avg = series_values(&total_avg?);
    let total_max = series_values(&total_max?);
    let total_count = series_values(&total_count?);
    let total_truncated = series_values(&total_truncated?);
    let total_partial = series_values(&total_partial?);
    let class_min = series_by_label(&class_min?, "class");
    let class_avg = series_by_label(&class_avg?, "class");
    let class_max = series_by_label(&class_max?, "class");
    let class_count = series_by_label(&class_count?, "class");
    let expected_samples = (step / 60).max(1) as u32;
    let mut total = Vec::new();
    let mut gaps = Vec::new();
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
        } else {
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
    let total_quality = total
        .iter()
        .map(|point| {
            (
                point.bucket_start.timestamp(),
                (point.truncated, point.partial),
            )
        })
        .collect::<BTreeMap<_, _>>();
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
                let (truncated, partial) = total_quality
                    .get(&bucket_start)
                    .copied()
                    .unwrap_or((false, samples_actual < expected_samples));
                points.push(Point {
                    bucket_start: DateTime::<Utc>::from_timestamp(bucket_start, 0)
                        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
                    min: class_value(class_min.get(class), evaluation).round() as u32,
                    avg: class_value(class_avg.get(class), evaluation),
                    max: class_value(class_max.get(class), evaluation).round() as u32,
                    samples_expected: expected_samples,
                    samples_actual,
                    truncated,
                    partial,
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
    if total.is_empty() && !reasons.iter().any(|reason| reason == "empty_window") {
        reasons.push("empty_window".to_string());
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

fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.timestamp())
}

pub(super) fn metric_value(series: &[MatrixSeries]) -> Option<f64> {
    series
        .iter()
        .filter_map(|series| series.values.last().map(|(_, value)| *value))
        .next_back()
}

fn labels_key(labels: &BTreeMap<String, String>) -> Vec<(String, String)> {
    labels
        .iter()
        .filter(|(key, _)| key.as_str() != "__name__")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Select the series whose underlying sample timestamp is newest. Instant queries return every
/// label set still inside Prometheus' lookback window; a separate `timestamp()` query tells us
/// which label set is the active one after a label change.
pub(super) fn newest_series_by_timestamp<'a>(
    series: &'a [MatrixSeries],
    timestamps: &[MatrixSeries],
) -> Option<&'a MatrixSeries> {
    let newest_by_labels = timestamps
        .iter()
        .filter_map(|series| {
            let (_, timestamp) = series.values.last()?;
            Some((labels_key(&series.labels), *timestamp))
        })
        .fold(
            BTreeMap::<Vec<(String, String)>, f64>::new(),
            |mut acc, (key, timestamp)| {
                acc.entry(key)
                    .and_modify(|current| {
                        if timestamp > *current {
                            *current = timestamp;
                        }
                    })
                    .or_insert(timestamp);
                acc
            },
        );
    if newest_by_labels.is_empty() {
        return series.last();
    }
    series
        .iter()
        .filter_map(|series| {
            let timestamp = *newest_by_labels.get(&labels_key(&series.labels))?;
            Some((timestamp, series))
        })
        .max_by(|left, right| {
            left.0
                .partial_cmp(&right.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(_, series)| series)
}

pub(super) fn matching_series_value(
    series: &[MatrixSeries],
    labels: &BTreeMap<String, String>,
) -> Option<f64> {
    series
        .iter()
        .find(|series| labels_key(&series.labels) == labels_key(labels))
        .and_then(|series| series.values.last().map(|(_, value)| *value))
}

pub(super) fn clamp_window_start(start: i64, end: i64, step: i64, max_window_seconds: i64) -> i64 {
    if start >= end {
        return start;
    }
    let step = step.max(1);
    let max_steps = (max_window_seconds / step).max(1);
    let span_steps = end.saturating_sub(start) / step;
    if span_steps <= max_steps {
        start
    } else {
        end.saturating_sub(max_steps.saturating_mul(step))
    }
}

fn floor_step(timestamp: i64, step: i64) -> i64 {
    timestamp.div_euclid(step) * step
}

fn align_up_step(timestamp: i64, step: i64) -> Option<i64> {
    let step = step.max(1);
    let remainder = timestamp.rem_euclid(step);
    if remainder == 0 {
        Some(timestamp)
    } else {
        timestamp.checked_add(step - remainder)
    }
}

fn expected_closed_5m_buckets(now: i64, day_start: i64) -> u32 {
    let last_closed = if now >= 300 {
        floor_step(now - 300, 300)
    } else {
        0
    };
    if last_closed < day_start {
        0
    } else {
        u32::try_from((last_closed - day_start) / 300 + 1)
            .unwrap_or(288)
            .min(288)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filesystem_metric_labels_split_the_last_dot() {
        let (metric, mount) =
            resource_metric_query_labels(None, "filesystem./mnt/disk.1.used_percent");
        assert_eq!(metric, "filesystem.used_percent");
        assert_eq!(mount.as_deref(), Some("/mnt/disk.1"));
    }
}
