use std::collections::BTreeMap;

use chrono::Utc;

use super::{
    ApiError, MatrixSeries, PrometheusQueryClient, api_error, clamp_window_start,
    expected_closed_5m_buckets, floor_step, label_escape, matching_series_value, metric_value,
    newest_series_by_timestamp, parse_rfc3339_unix, rfc3339, series_values, shift_series_values,
};
use crate::node_history::{TrafficReport, TrafficSeriesPoint, TrafficSummary, TrafficWindow};
use crate::prometheus_query::PrometheusQueryError;
use crate::traffic_source::{SamplingState, TrafficSampling, TrafficSource};

#[derive(Default, Clone)]
pub(super) struct TrafficBucketData {
    pub(super) up: BTreeMap<i64, f64>,
    pub(super) down: BTreeMap<i64, f64>,
    pub(super) complete: BTreeMap<i64, f64>,
    pub(super) observed: BTreeMap<i64, f64>,
}

pub(super) fn merge_traffic_data(target: &mut TrafficBucketData, source: TrafficBucketData) {
    target.up.extend(source.up);
    target.down.extend(source.down);
    target.complete.extend(source.complete);
    target.observed.extend(source.observed);
}

pub(super) async fn fetch_traffic_window(
    client: &PrometheusQueryClient,
    selector: &str,
    start: i64,
    end: i64,
    step: i64,
    daily: bool,
) -> Result<TrafficBucketData, ApiError> {
    if end < start {
        return Ok(TrafficBucketData::default());
    }
    let range = format!("{step}s");
    let (up_query, down_query) = if daily {
        (
            format!("sum_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[{range}])"),
            format!("sum_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[{range}])"),
        )
    } else {
        (
            format!("last_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[{range}])"),
            format!("last_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[{range}])"),
        )
    };
    let complete_query =
        format!("min_over_time(xp_traffic_bucket_complete{{{selector}}}[{range}])");
    let count_query = format!("count_over_time(xp_traffic_bucket_complete{{{selector}}}[{range}])");
    let eval_start = start.saturating_add(step);
    let eval_end = end.saturating_add(step);
    let (up, down, complete, observed) = tokio::join!(
        client.query_range(&up_query, eval_start, eval_end, step as u64),
        client.query_range(&down_query, eval_start, eval_end, step as u64),
        client.query_range(&complete_query, eval_start, eval_end, step as u64),
        client.query_range(&count_query, eval_start, eval_end, step as u64),
    );
    let shift = -step;
    Ok(TrafficBucketData {
        up: shift_series_values(&up.map_err(api_error)?, shift),
        down: shift_series_values(&down.map_err(api_error)?, shift),
        complete: shift_series_values(&complete.map_err(api_error)?, shift),
        observed: shift_series_values(&observed.map_err(api_error)?, shift),
    })
}

pub(super) async fn fetch_current_day_traffic(
    client: &PrometheusQueryClient,
    selector: &str,
    now: i64,
) -> Result<TrafficBucketData, ApiError> {
    let day_start = floor_step(now, 86_400);
    if now <= day_start {
        return Ok(TrafficBucketData::default());
    }
    // PromQL range selectors are left-open. `now - day_start` excludes the sample stamped at
    // `day_start`, which is yesterday's final 5-minute bucket.
    let range = format!("{}s", now.saturating_sub(day_start));
    let up_query = format!("sum_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[{range}])");
    let down_query =
        format!("sum_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[{range}])");
    let complete_query =
        format!("min_over_time(xp_traffic_bucket_complete{{{selector}}}[{range}])");
    let count_query = format!("count_over_time(xp_traffic_bucket_complete{{{selector}}}[{range}])");
    let (up, down, complete, observed) = tokio::join!(
        client.query_range(&up_query, now, now, 60),
        client.query_range(&down_query, now, now, 60),
        client.query_range(&complete_query, now, now, 60),
        client.query_range(&count_query, now, now, 60),
    );
    let remap = |series: Result<Vec<MatrixSeries>, PrometheusQueryError>| {
        let mut values = series_values(&series.map_err(api_error)?);
        let value = values.remove(&now);
        let mut out = BTreeMap::new();
        if let Some(value) = value {
            out.insert(day_start, value);
        }
        Ok::<_, ApiError>(out)
    };
    Ok(TrafficBucketData {
        up: remap(up)?,
        down: remap(down)?,
        complete: remap(complete)?,
        observed: remap(observed)?,
    })
}

fn build_traffic_points(
    data: &TrafficBucketData,
    start: i64,
    end: i64,
    step: i64,
    daily: bool,
    now: i64,
    today_start: i64,
) -> (Vec<TrafficSeriesPoint>, bool) {
    let mut points = Vec::new();
    let mut partial = false;
    let mut timestamp = start;
    while timestamp <= end {
        let observed = data
            .observed
            .get(&timestamp)
            .copied()
            .unwrap_or(0.0)
            .round() as u32;
        let present = data.up.contains_key(&timestamp)
            || data.down.contains_key(&timestamp)
            || data.complete.contains_key(&timestamp)
            || observed > 0;
        let expected = if daily && timestamp == today_start {
            expected_closed_5m_buckets(now, timestamp)
        } else if daily {
            288
        } else {
            1
        };
        let complete = if daily && timestamp == today_start && expected == 0 {
            true
        } else {
            present
                && expected > 0
                && observed >= expected
                && data
                    .complete
                    .get(&timestamp)
                    .is_some_and(|value| *value >= 0.5)
        };
        if !complete {
            partial = true;
        }
        let up = if present {
            data.up
                .get(&timestamp)
                .copied()
                .filter(|value| *value >= 0.0)
                .map(|value| value.round() as u64)
        } else {
            None
        };
        let down = if present {
            data.down
                .get(&timestamp)
                .copied()
                .filter(|value| *value >= 0.0)
                .map(|value| value.round() as u64)
        } else {
            None
        };
        if !(daily && timestamp == today_start && expected == 0) && (up.is_none() || down.is_none())
        {
            partial = true;
        }
        points.push(TrafficSeriesPoint {
            start_at: rfc3339(timestamp),
            end_at: rfc3339(timestamp.saturating_add(step)),
            uplink_bytes: up,
            downlink_bytes: down,
            total_bytes: up.zip(down).map(|(up, down)| up.saturating_add(down)),
            complete,
            is_current_day: daily && timestamp == today_start,
        });
        timestamp = timestamp.saturating_add(step);
    }
    (points, partial)
}

fn rolling_traffic_summary(
    daily: &TrafficBucketData,
    now: i64,
    today_start: i64,
) -> TrafficSummary {
    let start = today_start.saturating_sub(29 * 86_400);
    let mut uplink = 0u64;
    let mut downlink = 0u64;
    let mut complete = true;
    let mut tracking_since = None;
    let mut timestamp = start;
    while timestamp <= today_start {
        let observed = daily
            .observed
            .get(&timestamp)
            .copied()
            .unwrap_or(0.0)
            .round() as u32;
        let present = daily.up.contains_key(&timestamp)
            || daily.down.contains_key(&timestamp)
            || daily.complete.contains_key(&timestamp)
            || observed > 0;
        let expected = if timestamp == today_start {
            expected_closed_5m_buckets(now, timestamp)
        } else {
            288
        };
        if !present && expected > 0 {
            complete = false;
        } else if present {
            if tracking_since.is_none() {
                tracking_since = Some(rfc3339(timestamp));
            }
            if let Some(value) = daily.up.get(&timestamp).filter(|value| **value >= 0.0) {
                uplink = uplink.saturating_add(value.round() as u64);
            } else {
                complete = false;
            }
            if let Some(value) = daily.down.get(&timestamp).filter(|value| **value >= 0.0) {
                downlink = downlink.saturating_add(value.round() as u64);
            } else {
                complete = false;
            }
            complete &= expected == 0
                || (observed >= expected
                    && daily
                        .complete
                        .get(&timestamp)
                        .is_some_and(|value| *value >= 0.5));
        }
        timestamp = timestamp.saturating_add(86_400);
    }
    TrafficSummary {
        mode: "rolling_30d".to_string(),
        cycle_start_at: Some(rfc3339(start)),
        cycle_end_at: Some(rfc3339(today_start.saturating_add(86_400))),
        uplink_bytes: uplink,
        downlink_bytes: downlink,
        total_bytes: uplink.saturating_add(downlink),
        complete,
        tracking_since,
    }
}

pub(crate) async fn traffic_report(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
    window: TrafficWindow,
) -> Result<TrafficReport, ApiError> {
    traffic_report_at(
        client,
        cluster_id,
        node_id,
        window,
        Utc::now().timestamp().max(0),
    )
    .await
}

pub(crate) async fn traffic_report_at(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
    window: TrafficWindow,
    now: i64,
) -> Result<TrafficReport, ApiError> {
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let selector = format!("node=\"{node}\",cluster=\"{cluster}\"");
    let today_start = floor_step(now, 86_400);
    let latest_sample = floor_step(now, 300);
    let (start, end, step, daily) = match window {
        TrafficWindow::Hours24 => {
            let end = latest_sample.saturating_sub(300);
            (end.saturating_sub(287 * 300), end, 300_i64, false)
        }
        TrafficWindow::Days31 => (
            today_start.saturating_sub(30 * 86_400),
            today_start,
            86_400_i64,
            true,
        ),
    };
    let reference = match window {
        TrafficWindow::Hours24 => (
            start.saturating_sub(288 * 300),
            start.saturating_sub(300),
            300_i64,
            false,
        ),
        TrafficWindow::Days31 => (
            today_start.saturating_sub(61 * 86_400),
            today_start.saturating_sub(31 * 86_400),
            86_400_i64,
            true,
        ),
    };
    let max_window = client.max_window_seconds();
    let mut current_data = if daily {
        let current_end = end.saturating_sub(86_400);
        let current_start = clamp_window_start(start, current_end, step, max_window);
        fetch_traffic_window(client, &selector, current_start, current_end, step, true).await?
    } else {
        let current_start = clamp_window_start(start, end, step, max_window);
        fetch_traffic_window(client, &selector, current_start, end, step, false).await?
    };
    let reference_start = clamp_window_start(reference.0, reference.1, reference.2, max_window);
    let reference_data = fetch_traffic_window(
        client,
        &selector,
        reference_start,
        reference.1,
        reference.2,
        reference.3,
    )
    .await?;
    let mut summary_daily = if daily {
        current_data.clone()
    } else {
        let summary_end = today_start.saturating_sub(86_400);
        let summary_start = clamp_window_start(
            today_start.saturating_sub(29 * 86_400),
            summary_end,
            86_400,
            max_window,
        );
        fetch_traffic_window(client, &selector, summary_start, summary_end, 86_400, true).await?
    };
    if daily {
        let current_day = fetch_current_day_traffic(client, &selector, now).await?;
        merge_traffic_data(&mut current_data, current_day.clone());
        merge_traffic_data(&mut summary_daily, current_day);
    } else {
        let current_day = fetch_current_day_traffic(client, &selector, now).await?;
        merge_traffic_data(&mut summary_daily, current_day);
    }
    let cycle_uplink_query = format!("xp_traffic_cycle_uplink_bytes_total{{{selector}}}");
    let cycle_downlink_query = format!("xp_traffic_cycle_downlink_bytes_total{{{selector}}}");
    let cycle_complete_query = format!("xp_traffic_cycle_complete{{{selector}}}");
    let last_sample_query = format!("xp_traffic_last_sample_timestamp_seconds{{{selector}}}");
    let cycle_start_query = format!("xp_traffic_cycle_start_timestamp_seconds{{{selector}}}");
    let cycle_end_query = format!("xp_traffic_cycle_end_timestamp_seconds{{{selector}}}");
    let tracking_since_query =
        format!("xp_traffic_cycle_tracking_since_timestamp_seconds{{{selector}}}");
    let state_query = format!("xp_traffic_source_state{{{selector}}}");
    let cycle_up_timestamp_query =
        format!("timestamp(xp_traffic_cycle_uplink_bytes_total{{{selector}}})");
    let state_timestamp_query = format!("timestamp(xp_traffic_source_state{{{selector}}})");
    let overflow_window_end = match window {
        TrafficWindow::Hours24 => end.saturating_add(300),
        TrafficWindow::Days31 => today_start.saturating_add(86_400),
    }
    .min(now);
    let overflow_window_seconds = overflow_window_end.saturating_sub(start).max(60);
    let overflow_query = format!(
        "max_over_time(xp_metrics_replay_overflow{{{selector},stream=\"traffic\"}}[{}s])",
        overflow_window_seconds
    );
    let (
        cup,
        cdown,
        cdone,
        last,
        cstart,
        cend,
        ctracking,
        state,
        overflow,
        cycle_up_timestamp,
        state_timestamp,
    ) = tokio::join!(
        client.query_range(&cycle_uplink_query, now, now, 60),
        client.query_range(&cycle_downlink_query, now, now, 60),
        client.query_range(&cycle_complete_query, now, now, 60),
        client.query_range(&last_sample_query, now, now, 60),
        client.query_range(&cycle_start_query, now, now, 60),
        client.query_range(&cycle_end_query, now, now, 60),
        client.query_range(&tracking_since_query, now, now, 60),
        client.query_range(&state_query, now, now, 60),
        client.query_range(
            &overflow_query,
            overflow_window_end,
            overflow_window_end,
            60,
        ),
        client.query_range(&cycle_up_timestamp_query, now, now, 60),
        client.query_range(&state_timestamp_query, now, now, 60),
    );
    let (mut current, mut partial) =
        build_traffic_points(&current_data, start, end, step, daily, now, today_start);
    let (mut reference_points, reference_partial) = build_traffic_points(
        &reference_data,
        reference.0,
        reference.1,
        reference.2,
        reference.3,
        now,
        today_start,
    );
    partial |= reference_partial;
    let cup = cup.map_err(api_error)?;
    let cdown = cdown.map_err(api_error)?;
    let cdone = cdone.map_err(api_error)?;
    let cstart = cstart.map_err(api_error)?;
    let cend = cend.map_err(api_error)?;
    let ctracking = ctracking.map_err(api_error)?;
    let cycle_up_timestamp = cycle_up_timestamp.map_err(api_error)?;
    let selected_cycle_up = newest_series_by_timestamp(&cup, &cycle_up_timestamp);
    let cycle_labels = selected_cycle_up.map(|series| &series.labels);
    let cycle_mode = cycle_labels
        .and_then(|labels| labels.get("mode").cloned())
        .unwrap_or_else(|| "monthly".to_string());
    let cycle_value = |series: &[MatrixSeries]| {
        cycle_labels
            .and_then(|labels| matching_series_value(series, labels))
            .or_else(|| metric_value(series))
    };
    let cycle_up = selected_cycle_up
        .and_then(|series| series.values.last().map(|(_, value)| *value))
        .map(|value| value.round() as u64)
        .or_else(|| metric_value(&cup).map(|value| value.round() as u64));
    let cycle_down = cycle_value(&cdown).map(|value| value.round() as u64);
    let cycle_complete = cycle_value(&cdone).is_some_and(|value| value >= 0.5);
    let cycle_start_at = cycle_value(&cstart).map(|value| rfc3339(value.round() as i64));
    let cycle_end_at = cycle_value(&cend).map(|value| rfc3339(value.round() as i64));
    let tracking_since = cycle_value(&ctracking).map(|value| rfc3339(value.round() as i64));
    let last_sample_at =
        metric_value(&last.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let state_series = state.map_err(api_error)?;
    let state_timestamp = state_timestamp.map_err(api_error)?;
    let selected_state = newest_series_by_timestamp(&state_series, &state_timestamp);
    let sampling = selected_state.and_then(|series| {
        let labels = &series.labels;
        let state = match labels.get("state").map(String::as_str) {
            Some("active") => SamplingState::Active,
            Some("unavailable") => SamplingState::Unavailable,
            Some("unsupported") => SamplingState::Unsupported,
            _ => return None,
        };
        let source = match labels.get("source").map(String::as_str) {
            Some("xray") => TrafficSource::Xray,
            Some("xp_proxy") => TrafficSource::XpProxy,
            _ => return None,
        };
        Some(TrafficSampling {
            state,
            source,
            detail: None,
        })
    });
    let replay_overflow =
        metric_value(&overflow.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let has_cycle = cycle_mode == "monthly" && cycle_up.is_some() && cycle_down.is_some();
    let mut summary = if has_cycle {
        TrafficSummary {
            mode: "cycle".to_string(),
            cycle_start_at,
            cycle_end_at,
            uplink_bytes: cycle_up.unwrap_or(0),
            downlink_bytes: cycle_down.unwrap_or(0),
            total_bytes: cycle_up
                .unwrap_or(0)
                .saturating_add(cycle_down.unwrap_or(0)),
            complete: cycle_complete,
            tracking_since,
        }
    } else {
        rolling_traffic_summary(&summary_daily, now, today_start)
    };
    let mut warnings = Vec::new();
    let sample_is_stale = last_sample_at
        .as_deref()
        .and_then(parse_rfc3339_unix)
        .is_none_or(|sampled_at| floor_step(sampled_at, 300) < latest_sample);
    if sample_is_stale {
        summary.complete = false;
        partial = true;
        warnings.push("traffic sample is stale at the current UTC boundary".to_string());
    }
    if daily
        && sample_is_stale
        && let Some(point) = current.iter_mut().find(|point| point.is_current_day)
    {
        point.uplink_bytes = None;
        point.downlink_bytes = None;
        point.total_bytes = None;
        point.complete = false;
    }
    let degraded = sampling
        .as_ref()
        .is_some_and(|sampling| sampling.state != SamplingState::Active);
    if let Some(sampling) = sampling.as_ref().filter(|sampling| !sampling.is_active()) {
        summary.complete = false;
        partial = true;
        warnings.push(format!(
            "traffic sampling {} for {}: {}",
            match sampling.state {
                SamplingState::Unavailable => "unavailable",
                SamplingState::Unsupported => "unsupported",
                SamplingState::Active => "active",
            },
            sampling.source.as_str(),
            sampling.detail.as_deref().unwrap_or("no detail")
        ));
        for point in current.iter_mut().chain(reference_points.iter_mut()) {
            point.uplink_bytes = None;
            point.downlink_bytes = None;
            point.total_bytes = None;
            point.complete = false;
        }
    }
    if replay_overflow {
        summary.complete = false;
        partial = true;
        for point in current.iter_mut().chain(reference_points.iter_mut()) {
            point.complete = false;
        }
        warnings.push("traffic replay buffer overflowed".to_string());
    }
    let current_day_empty = daily && expected_closed_5m_buckets(now, today_start) == 0;
    let is_expected_empty_point =
        |point: &TrafficSeriesPoint| current_day_empty && point.is_current_day;
    if current.iter().any(|point| {
        !is_expected_empty_point(point)
            && (point.uplink_bytes.is_none() || point.downlink_bytes.is_none())
    }) {
        warnings.push("sampling gap in current window".to_string());
    }
    if reference_points
        .iter()
        .any(|point| point.uplink_bytes.is_none() || point.downlink_bytes.is_none())
    {
        warnings.push("sampling gap in reference window".to_string());
    }
    partial |= degraded
        || !summary.complete
        || current.iter().any(|point| {
            !is_expected_empty_point(point) && (point.uplink_bytes.is_none() || !point.complete)
        })
        || reference_points
            .iter()
            .any(|point| point.uplink_bytes.is_none() || !point.complete);
    warnings.sort();
    warnings.dedup();
    let (window_start_at, window_end_at) = match window {
        TrafficWindow::Hours24 => (rfc3339(start), rfc3339(end.saturating_add(300))),
        TrafficWindow::Days31 => (rfc3339(start), rfc3339(today_start.saturating_add(86_400))),
    };
    Ok(TrafficReport {
        window: window.as_str().to_string(),
        window_start_at,
        window_end_at,
        timezone: "UTC".to_string(),
        summary,
        current,
        reference: Some(reference_points),
        partial,
        sampling,
        last_sample_at,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_day_without_closed_buckets_is_not_partial() {
        let today_start = 1_765_000_000_i64.div_euclid(86_400) * 86_400;
        let now = today_start + 60;
        let data = TrafficBucketData::default();
        let (points, partial) = build_traffic_points(
            &data,
            today_start,
            today_start,
            86_400,
            true,
            now,
            today_start,
        );
        assert_eq!(points.len(), 1);
        assert!(points[0].complete);
        assert!(!partial);

        let mut daily = TrafficBucketData::default();
        for offset in 0..30 {
            let timestamp = today_start - (29 - offset) * 86_400;
            daily.up.insert(timestamp, 1.0);
            daily.down.insert(timestamp, 1.0);
            daily.complete.insert(timestamp, 1.0);
            daily.observed.insert(timestamp, 288.0);
        }
        let summary = rolling_traffic_summary(&daily, now, today_start);
        assert!(summary.complete);
    }

    #[test]
    fn current_day_marks_missing_closed_buckets_partial() {
        let today_start = 1_765_000_000_i64.div_euclid(86_400) * 86_400;
        let now = today_start + 600;
        let mut data = TrafficBucketData::default();
        data.up.insert(today_start, 1.0);
        data.down.insert(today_start, 1.0);
        data.complete.insert(today_start, 1.0);
        data.observed.insert(today_start, 1.0);
        let (points, partial) = build_traffic_points(
            &data,
            today_start,
            today_start,
            86_400,
            true,
            now,
            today_start,
        );
        assert_eq!(points.len(), 1);
        assert!(!points[0].complete);
        assert!(partial);
    }
}
