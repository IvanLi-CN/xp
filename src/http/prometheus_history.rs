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

use super::tcp_connections::{HistorySnapshot, HistoryWindow, RequestedResolution, SnapshotSeries};
use super::{
    AdminEndpointProbeHistoryNode, AdminEndpointProbeHistoryResponse,
    AdminEndpointProbeHistorySlot, compute_latency_p50_p95_ms, probe_status_for_counts,
};
use crate::node_history::{
    NodeHistoryComponentDayStatus, NodeHistoryComponentStatusEvent,
    NodeHistoryDailyComponentStatus, NodeHistoryDailyTraffic, NodeHistorySnapshot,
    NodeTrafficBucket, NodeTrafficDailyBucket, NodeTrafficRollupSnapshot, TrafficCycleAccumulator,
};
use crate::node_history::{TrafficReport, TrafficSeriesPoint, TrafficSummary, TrafficWindow};
use crate::node_runtime::{RuntimeComponent, RuntimeStatus};
use crate::tcp_connection_history::{ConnectionClass, Point, Resolution};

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
        _ if span_seconds <= 14 * 24 * 60 * 60 => "1m",
        _ if span_seconds <= 104 * 24 * 60 * 60 => "15m",
        _ => "1h",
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
            "node=\"{node}\",cluster=\"{cluster}\"}}[{window}])"
        ),
        node = node,
        cluster = cluster,
        window = window
    );
    let expected_query = format!(
        concat!(
            "avg_over_time(xp_resource_samples_expected{{",
            "node=\"{node}\",cluster=\"{cluster}\"}}[{window}])"
        ),
        node = node,
        cluster = cluster,
        window = window
    );
    let (values, captured, expected) = tokio::join!(
        client.query_range(&value_query, aligned_start, aligned_end, step),
        client.query_range(&captured_query, aligned_start, aligned_end, step),
        client.query_range(&expected_query, aligned_start, aligned_end, step),
    );
    let values = series_values(&values.map_err(api_error)?);
    let captured = series_values(&captured.map_err(api_error)?);
    let expected = series_values(&expected.map_err(api_error)?);
    let mut points = Vec::new();
    let mut gaps: Vec<ResourceGap> = Vec::new();
    let mut timestamp = aligned_start;
    while timestamp <= aligned_end {
        if timestamp >= start {
            let observed = values.get(&timestamp).copied();
            let expected_samples = expected.get(&timestamp).copied().unwrap_or(0.0);
            let captured_samples = captured.get(&timestamp).copied().unwrap_or(0.0);
            let quality_gap = expected_samples > 0.0 && captured_samples < expected_samples;
            if let Some(value) = observed {
                if let Some(observed_at) = DateTime::<Utc>::from_timestamp(timestamp, 0) {
                    points.push(ResourceSeriesPoint {
                        observed_at: observed_at.to_rfc3339(),
                        value: Some(value),
                        capability: Capability::Supported,
                    });
                }
                if quality_gap {
                    push_gap(&mut gaps, timestamp, "resource_capture_gap");
                }
            } else if expected_samples > 0.0 || captured_samples > 0.0 {
                push_gap(&mut gaps, timestamp, "resource_no_sample");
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
        quality: if !gaps.is_empty() || points.is_empty() {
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

fn push_gap(gaps: &mut Vec<ResourceGap>, bucket: i64, reason_code: &str) {
    if let Some(last) = gaps.last_mut()
        && last.reason_code == reason_code
        && last.to_bucket_start_unix_seconds.saturating_add(60) >= bucket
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

fn tcp_point(timestamp: i64, value: f64) -> Point {
    let value = value.max(0.0).round() as u32;
    Point {
        bucket_start: DateTime::<Utc>::from_timestamp(timestamp, 0)
            .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
        min: value,
        avg: f64::from(value),
        max: value,
        samples_expected: 1,
        samples_actual: 1,
        truncated: false,
        partial: false,
    }
}

pub(super) async fn tcp_connection_history(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
    window: HistoryWindow,
    requested_resolution: RequestedResolution,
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
    let aligned_start = (start + step - 1) / step * step;
    let aligned_end = end / step * step;
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let total_query = format!("xp_tcp_connections_total{{node=\"{node}\",cluster=\"{cluster}\"}}");
    let class_query = format!("xp_tcp_connections_class{{node=\"{node}\",cluster=\"{cluster}\"}}");
    let (total_series, class_series) = tokio::join!(
        client.query_range(&total_query, aligned_start, aligned_end, step as u64),
        client.query_range(&class_query, aligned_start, aligned_end, step as u64),
    );
    let total_series = total_series.map_err(api_error)?;
    let class_series = class_series.map_err(api_error)?;
    let total_values = series_values(&total_series);
    let total = total_values
        .iter()
        .map(|(timestamp, value)| tcp_point(*timestamp, *value))
        .collect::<Vec<_>>();
    let by_class = series_by_label(&class_series, "class");
    let classes = by_class
        .into_iter()
        .filter_map(|(class, values)| {
            let class = ConnectionClass::parse(&class)?;
            let points = values
                .iter()
                .map(|(timestamp, value)| tcp_point(*timestamp, *value))
                .collect::<Vec<_>>();
            Some(SnapshotSeries {
                class: class.as_str().to_string(),
                approximate: resolved == Some(Resolution::Daily),
                points,
            })
        })
        .collect::<Vec<_>>();
    let watermark = total.last().map(|point| point.bucket_start.to_rfc3339());
    let quality = if total.is_empty() {
        "partial"
    } else {
        "complete"
    };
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
        reasons: Vec::new(),
        gaps: Vec::new(),
        deleted_subjects: Vec::new(),
        subjects_truncated: false,
        subjects_omitted: false,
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
    let (uplink_query, downlink_query, complete_query) = if daily {
        (
            format!("sum_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[1d])"),
            format!("sum_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[1d])"),
            format!("min_over_time(xp_traffic_bucket_complete{{{selector}}}[1d])"),
        )
    } else {
        (
            format!("xp_traffic_uplink_bytes_delta{{{selector}}}"),
            format!("xp_traffic_downlink_bytes_delta{{{selector}}}"),
            format!("xp_traffic_bucket_complete{{{selector}}}"),
        )
    };
    let cycle_uplink_query = format!("xp_traffic_cycle_uplink_bytes_total{{{selector}}}");
    let cycle_downlink_query = format!("xp_traffic_cycle_downlink_bytes_total{{{selector}}}");
    let cycle_complete_query = format!("xp_traffic_cycle_complete{{{selector}}}");
    let last_sample_query = format!("xp_traffic_last_sample_timestamp_seconds{{{selector}}}");
    let (up, down, done, cup, cdown, cdone, last) = tokio::join!(
        client.query_range(&uplink_query, aligned_start, aligned_end, step),
        client.query_range(&downlink_query, aligned_start, aligned_end, step),
        client.query_range(&complete_query, aligned_start, aligned_end, step),
        client.query_range(&cycle_uplink_query, aligned_end, aligned_end, 60),
        client.query_range(&cycle_downlink_query, aligned_end, aligned_end, 60),
        client.query_range(&cycle_complete_query, aligned_end, aligned_end, 60),
        client.query_range(&last_sample_query, aligned_end, aligned_end, 60),
    );
    let uplink = series_values(&up.map_err(api_error)?);
    let downlink = series_values(&down.map_err(api_error)?);
    let complete = series_values(&done.map_err(api_error)?);
    let mut timestamps = uplink
        .keys()
        .chain(downlink.keys())
        .chain(complete.keys())
        .copied()
        .collect::<Vec<_>>();
    timestamps.sort_unstable();
    timestamps.dedup();
    let mut current = Vec::with_capacity(timestamps.len());
    let mut partial = timestamps.is_empty();
    for timestamp in timestamps {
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
    }
    let cycle_up = metric_value(&cup.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_down = metric_value(&cdown.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_complete = metric_value(&cdone.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let sum_up = current
        .iter()
        .filter_map(|point| point.uplink_bytes)
        .sum::<u64>();
    let sum_down = current
        .iter()
        .filter_map(|point| point.downlink_bytes)
        .sum::<u64>();
    let uplink_total = cycle_up.unwrap_or(sum_up);
    let downlink_total = cycle_down.unwrap_or(sum_down);
    let last_sample_at =
        metric_value(&last.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    if cycle_up.is_none() || cycle_down.is_none() {
        partial = true;
    }
    Ok(TrafficReport {
        window: window.as_str().to_string(),
        window_start_at: rfc3339(aligned_start),
        window_end_at: rfc3339(aligned_end),
        timezone: "UTC".to_string(),
        summary: TrafficSummary {
            mode: "monthly".to_string(),
            cycle_start_at: None,
            cycle_end_at: None,
            uplink_bytes: uplink_total,
            downlink_bytes: downlink_total,
            total_bytes: uplink_total.saturating_add(downlink_total),
            complete: cycle_complete && !partial,
            tracking_since: None,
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

fn parse_component(value: &str) -> Option<RuntimeComponent> {
    match value {
        "xp" => Some(RuntimeComponent::Xp),
        "xray" => Some(RuntimeComponent::Xray),
        "cloudflared" => Some(RuntimeComponent::Cloudflared),
        "ddns" => Some(RuntimeComponent::Ddns),
        _ => None,
    }
}

fn parse_status(value: &str) -> Option<RuntimeStatus> {
    match value {
        "disabled" => Some(RuntimeStatus::Disabled),
        "up" => Some(RuntimeStatus::Up),
        "degraded" => Some(RuntimeStatus::Degraded),
        "down" => Some(RuntimeStatus::Down),
        "unknown" => Some(RuntimeStatus::Unknown),
        _ => None,
    }
}

pub(super) async fn node_history_snapshot(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
) -> Result<NodeHistorySnapshot, ApiError> {
    let now = Utc::now().timestamp().max(0);
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let selector = format!("node=\"{node}\",cluster=\"{cluster}\"");
    let runtime_query = format!("xp_runtime_component_status{{{selector}}}");
    let five_up = format!("xp_traffic_uplink_bytes_delta{{{selector}}}");
    let five_down = format!("xp_traffic_downlink_bytes_delta{{{selector}}}");
    let five_complete = format!("xp_traffic_bucket_complete{{{selector}}}");
    let daily_up = format!("sum_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[1d])");
    let daily_down = format!("sum_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[1d])");
    let daily_complete = format!("min_over_time(xp_traffic_bucket_complete{{{selector}}}[1d])");
    let cycle_up_query = format!("xp_traffic_cycle_uplink_bytes_total{{{selector}}}");
    let cycle_down_query = format!("xp_traffic_cycle_downlink_bytes_total{{{selector}}}");
    let cycle_complete_query = format!("xp_traffic_cycle_complete{{{selector}}}");
    let last_sample_query = format!("xp_traffic_last_sample_timestamp_seconds{{{selector}}}");
    let runtime_start = (now - 7 * 24 * 60 * 60) / 3600 * 3600;
    let runtime_end = now / 3600 * 3600;
    let five_start = (now - 24 * 60 * 60 + 299) / 300 * 300;
    let five_end = now / 300 * 300;
    let daily_start = (now - 31 * 24 * 60 * 60 + 86_399) / 86_400 * 86_400;
    let daily_end = now / 86_400 * 86_400;
    let (
        runtime,
        five_up,
        five_down,
        five_complete,
        daily_up,
        daily_down,
        daily_complete,
        cycle_up,
        cycle_down,
        cycle_complete,
        last_sample,
    ) = tokio::join!(
        client.query_range(&runtime_query, runtime_start, runtime_end, 3600),
        client.query_range(&five_up, five_start, five_end, 300),
        client.query_range(&five_down, five_start, five_end, 300),
        client.query_range(&five_complete, five_start, five_end, 300),
        client.query_range(&daily_up, daily_start, daily_end, 86_400),
        client.query_range(&daily_down, daily_start, daily_end, 86_400),
        client.query_range(&daily_complete, daily_start, daily_end, 86_400),
        client.query_range(&cycle_up_query, now, now, 60),
        client.query_range(&cycle_down_query, now, now, 60),
        client.query_range(&cycle_complete_query, now, now, 60),
        client.query_range(&last_sample_query, now, now, 60),
    );
    let runtime_series = runtime.map_err(api_error)?;
    let five_up = series_values(&five_up.map_err(api_error)?);
    let five_down = series_values(&five_down.map_err(api_error)?);
    let five_complete = series_values(&five_complete.map_err(api_error)?);
    let daily_up = series_values(&daily_up.map_err(api_error)?);
    let daily_down = series_values(&daily_down.map_err(api_error)?);
    let daily_complete = series_values(&daily_complete.map_err(api_error)?);
    let mut per_component: BTreeMap<String, BTreeMap<i64, RuntimeStatus>> = BTreeMap::new();
    for series in &runtime_series {
        let Some(component) = series
            .labels
            .get("component")
            .and_then(|value| parse_component(value))
        else {
            continue;
        };
        let Some(status) = series
            .labels
            .get("status")
            .and_then(|value| parse_status(value))
        else {
            continue;
        };
        for (timestamp, value) in &series.values {
            if *value >= 0.5 {
                per_component
                    .entry(component.as_str().to_string())
                    .or_default()
                    .insert(timestamp.floor() as i64, status);
            }
        }
    }
    let mut daily_status: BTreeMap<String, BTreeMap<String, (RuntimeStatus, String)>> =
        BTreeMap::new();
    let mut events = Vec::new();
    for (component_name, values) in &per_component {
        let Some(component) = parse_component(component_name) else {
            continue;
        };
        let mut previous: Option<RuntimeStatus> = None;
        for (timestamp, status) in values {
            let observed_at = rfc3339(*timestamp);
            let date = observed_at[..10].to_string();
            daily_status
                .entry(date)
                .or_default()
                .insert(component_name.clone(), (*status, observed_at.clone()));
            if let Some(from) = previous
                && from != *status
            {
                events.push(NodeHistoryComponentStatusEvent {
                    event_id: format!("prom:{component_name}:{timestamp}"),
                    occurred_at: observed_at.clone(),
                    component,
                    message: format!(
                        "status changed from {} to {}",
                        from.as_str(),
                        status.as_str()
                    ),
                    from_status: Some(from),
                    to_status: Some(*status),
                });
            }
            previous = Some(*status);
        }
    }
    let mut daily_component_status = daily_status
        .into_iter()
        .map(|(date, components)| NodeHistoryDailyComponentStatus {
            date,
            components: components
                .into_iter()
                .filter_map(|(component, (status, observed_at))| {
                    Some(NodeHistoryComponentDayStatus {
                        component: parse_component(&component)?,
                        status,
                        observed_at,
                    })
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    daily_component_status.sort_by(|left, right| left.date.cmp(&right.date));
    events.sort_by(|left, right| left.occurred_at.cmp(&right.occurred_at));

    let mut five_timestamps = five_up
        .keys()
        .chain(five_down.keys())
        .chain(five_complete.keys())
        .copied()
        .collect::<Vec<_>>();
    five_timestamps.sort_unstable();
    five_timestamps.dedup();
    let five_minute = five_timestamps
        .into_iter()
        .map(|timestamp| NodeTrafficBucket {
            start_at: rfc3339(timestamp),
            end_at: rfc3339(timestamp.saturating_add(300)),
            uplink_bytes: five_up
                .get(&timestamp)
                .filter(|value| **value >= 0.0)
                .map(|value| value.round() as u64),
            downlink_bytes: five_down
                .get(&timestamp)
                .filter(|value| **value >= 0.0)
                .map(|value| value.round() as u64),
            complete: five_complete
                .get(&timestamp)
                .is_some_and(|value| *value >= 0.5),
            warnings: Vec::new(),
        })
        .collect::<Vec<_>>();
    let mut daily_timestamps = daily_up
        .keys()
        .chain(daily_down.keys())
        .chain(daily_complete.keys())
        .copied()
        .collect::<Vec<_>>();
    daily_timestamps.sort_unstable();
    daily_timestamps.dedup();
    let daily = daily_timestamps
        .into_iter()
        .map(|timestamp| {
            let start_at = rfc3339(timestamp);
            NodeTrafficDailyBucket {
                date: start_at[..10].to_string(),
                uplink_bytes: daily_up
                    .get(&timestamp)
                    .filter(|value| **value >= 0.0)
                    .map(|value| value.round() as u64),
                downlink_bytes: daily_down
                    .get(&timestamp)
                    .filter(|value| **value >= 0.0)
                    .map(|value| value.round() as u64),
                complete: daily_complete
                    .get(&timestamp)
                    .is_some_and(|value| *value >= 0.5),
                warnings: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    let daily_traffic = daily
        .iter()
        .map(|bucket| NodeHistoryDailyTraffic {
            date: bucket.date.clone(),
            uplink_bytes: bucket.uplink_bytes.unwrap_or(0),
            downlink_bytes: bucket.downlink_bytes.unwrap_or(0),
            updated_at: rfc3339(now),
        })
        .collect::<Vec<_>>();
    let cycle_up = metric_value(&cycle_up.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_down =
        metric_value(&cycle_down.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_complete =
        metric_value(&cycle_complete.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let last_sample_at =
        metric_value(&last_sample.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let cycle = cycle_up
        .zip(cycle_down)
        .map(|(uplink_bytes, downlink_bytes)| TrafficCycleAccumulator {
            mode: "monthly".to_string(),
            start_at: rfc3339(daily_start),
            end_at: rfc3339(now),
            uplink_bytes,
            downlink_bytes,
            complete: cycle_complete,
            tracking_since: rfc3339(daily_start),
            warnings: Vec::new(),
        });
    Ok(NodeHistorySnapshot {
        node_id: node_id.to_string(),
        last_synced_at: Some(rfc3339(now)),
        last_sync_error: None,
        daily_traffic,
        daily_component_status,
        component_status_events: events,
        traffic: Some(NodeTrafficRollupSnapshot {
            five_minute,
            daily,
            cycle,
            last_sample_at,
        }),
        sampling: None,
        user_traffic_users: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_auto_prefers_minute_then_fifteen_then_hour() {
        assert_eq!(resolution_for(60 * 60, None), "1m");
        assert_eq!(resolution_for(15 * 24 * 60 * 60, None), "15m");
        assert_eq!(resolution_for(60 * 24 * 60 * 60, None), "1h");
        assert_eq!(resolution_for(60, Some("15m")), "15m");
    }

    #[test]
    fn label_escape_quotes_backslashes_and_quotes() {
        assert_eq!(label_escape("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }
}
