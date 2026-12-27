use super::*;
use crate::node_history::{
    NodeHistoryComponentDayStatus, NodeHistoryComponentStatusEvent,
    NodeHistoryDailyComponentStatus, NodeHistoryDailyTraffic, NodeHistorySnapshot,
    NodeTrafficBucket, NodeTrafficDailyBucket, NodeTrafficRollupSnapshot, TrafficCycleAccumulator,
};
use crate::node_runtime::{NodeRuntimeEventKind, RuntimeComponent, RuntimeStatus};
use crate::traffic_source::{SamplingState, TrafficSampling, TrafficSource};
use std::collections::{BTreeMap, BTreeSet};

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

fn parse_event_kind(value: &str) -> Option<NodeRuntimeEventKind> {
    match value {
        "status_changed" => Some(NodeRuntimeEventKind::StatusChanged),
        "restart_requested" => Some(NodeRuntimeEventKind::RestartRequested),
        "restart_succeeded" => Some(NodeRuntimeEventKind::RestartSucceeded),
        "restart_failed" => Some(NodeRuntimeEventKind::RestartFailed),
        _ => None,
    }
}

fn runtime_event_observations(series: &[MatrixSeries]) -> Vec<NodeHistoryComponentStatusEvent> {
    let mut events = BTreeMap::new();
    for series in series {
        let Some(component) = series
            .labels
            .get("component")
            .and_then(|value| parse_component(value))
        else {
            continue;
        };
        let Some(kind) = series
            .labels
            .get("kind")
            .and_then(|value| parse_event_kind(value))
        else {
            continue;
        };
        if kind == NodeRuntimeEventKind::StatusChanged {
            continue;
        }
        let to_status = series
            .labels
            .get("status")
            .and_then(|value| parse_status(value));
        let message = match kind {
            NodeRuntimeEventKind::StatusChanged => continue,
            NodeRuntimeEventKind::RestartRequested => {
                format!("{} restart requested", component.as_str())
            }
            NodeRuntimeEventKind::RestartSucceeded => {
                format!("{} restart request accepted", component.as_str())
            }
            NodeRuntimeEventKind::RestartFailed => {
                format!("{} restart request failed", component.as_str())
            }
        };
        for (_, value) in &series.values {
            let occurred_at = value.round() as i64;
            if occurred_at <= 0 {
                continue;
            }
            let event_id = format!(
                "prom:{}:{}:{occurred_at}",
                component.as_str(),
                kind.as_str()
            );
            events
                .entry(event_id.clone())
                .or_insert_with(|| NodeHistoryComponentStatusEvent {
                    event_id,
                    occurred_at: rfc3339(occurred_at),
                    component,
                    message: message.clone(),
                    from_status: None,
                    to_status,
                });
        }
    }
    events.into_values().collect()
}

fn runtime_observations(series: &[MatrixSeries]) -> BTreeMap<String, BTreeMap<i64, RuntimeStatus>> {
    let mut out: BTreeMap<String, BTreeMap<i64, RuntimeStatus>> = BTreeMap::new();
    for series in series {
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
        for (_, timestamp) in &series.values {
            if *timestamp > 0.0 {
                out.entry(component.as_str().to_string())
                    .or_default()
                    .insert(timestamp.floor() as i64, status);
            }
        }
    }
    out
}

fn runtime_history_views(
    series: &[MatrixSeries],
    event_series: &[MatrixSeries],
    runtime_start: i64,
    event_start: i64,
    today_start: i64,
) -> (
    Vec<NodeHistoryDailyComponentStatus>,
    Vec<NodeHistoryComponentStatusEvent>,
) {
    let observations = runtime_observations(series);
    let mut events = runtime_event_observations(event_series);
    for (component_name, values) in &observations {
        let Some(component) = parse_component(component_name) else {
            continue;
        };
        let mut previous: Option<RuntimeStatus> = None;
        for (timestamp, status) in values {
            if *timestamp >= event_start
                && let Some(from) = previous
                && from != *status
            {
                events.push(NodeHistoryComponentStatusEvent {
                    event_id: format!("prom:{component_name}:{timestamp}"),
                    occurred_at: rfc3339(*timestamp),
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
    events.sort_by(|left, right| {
        right
            .occurred_at
            .cmp(&left.occurred_at)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
    events.retain(|event| {
        parse_rfc3339_unix(&event.occurred_at).is_some_and(|timestamp| timestamp >= event_start)
    });
    events.truncate(50);

    let mut daily = Vec::new();
    let mut day = floor_step(runtime_start, 86_400);
    while day <= today_start {
        let day_end = day.saturating_add(86_399);
        let mut components = Vec::new();
        for (component_name, values) in &observations {
            let Some(component) = parse_component(component_name) else {
                continue;
            };
            if let Some((timestamp, status)) = values.range(day..=day_end).next_back() {
                components.push(NodeHistoryComponentDayStatus {
                    component,
                    status: *status,
                    observed_at: rfc3339(*timestamp),
                });
            }
        }
        components.sort_by_key(|component| component.component);
        if !components.is_empty() {
            let date = rfc3339(day);
            daily.push(NodeHistoryDailyComponentStatus {
                date: date[..10].to_string(),
                components,
            });
        }
        let Some(next) = day.checked_add(86_400) else {
            break;
        };
        day = next;
    }
    (daily, events)
}

fn mark_five_minute_replay_overflow(five_minute: &mut [NodeTrafficBucket]) {
    let warning = "traffic replay buffer overflowed".to_string();
    for bucket in five_minute {
        bucket.complete = false;
        bucket.warnings.push(warning.clone());
    }
}

fn mark_daily_replay_overflow(daily: &mut [NodeTrafficDailyBucket]) {
    let warning = "traffic replay buffer overflowed".to_string();
    for bucket in daily {
        bucket.complete = false;
        bucket.warnings.push(warning.clone());
    }
}

fn mark_cycle_replay_overflow(cycle: &mut Option<TrafficCycleAccumulator>) {
    let warning = "traffic replay buffer overflowed".to_string();
    if let Some(cycle) = cycle {
        cycle.complete = false;
        cycle.warnings.push(warning);
    }
}

pub(crate) async fn node_history_snapshot(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    node_id: &str,
) -> Result<NodeHistorySnapshot, ApiError> {
    let now = Utc::now().timestamp().max(0);
    let node = label_escape(node_id);
    let cluster = label_escape(cluster_id);
    let selector = format!("node=\"{node}\",cluster=\"{cluster}\"");
    let today_start = floor_step(now, 86_400);
    let latest_sample = floor_step(now, 300);
    let max_days = (client.max_window_seconds() / 86_400).clamp(1, 90);
    let runtime_days = max_days.min(90);
    let event_days = max_days.min(7);
    let daily_days = max_days.min(90);
    let runtime_query = format!("timestamp(xp_runtime_component_status{{{selector}}})");
    let cycle_up_query = format!("xp_traffic_cycle_uplink_bytes_total{{{selector}}}");
    let cycle_down_query = format!("xp_traffic_cycle_downlink_bytes_total{{{selector}}}");
    let cycle_complete_query = format!("xp_traffic_cycle_complete{{{selector}}}");
    let last_sample_query = format!("xp_traffic_last_sample_timestamp_seconds{{{selector}}}");
    let cycle_start_query = format!("xp_traffic_cycle_start_timestamp_seconds{{{selector}}}");
    let cycle_end_query = format!("xp_traffic_cycle_end_timestamp_seconds{{{selector}}}");
    let tracking_since_query =
        format!("xp_traffic_cycle_tracking_since_timestamp_seconds{{{selector}}}");
    let state_query = format!("xp_traffic_source_state{{{selector}}}");
    let event_query = format!("xp_runtime_component_event_timestamp_seconds{{{selector}}}");
    let cycle_up_timestamp_query =
        format!("timestamp(xp_traffic_cycle_uplink_bytes_total{{{selector}}})");
    let state_timestamp_query = format!("timestamp(xp_traffic_source_state{{{selector}}})");
    let runtime_daily_start =
        floor_step(today_start.saturating_sub((runtime_days - 1) * 86_400), 300);
    let runtime_event_start =
        floor_step(now.saturating_sub(event_days * 86_400), 300).max(runtime_daily_start);
    let five_end = latest_sample.saturating_sub(300);
    let five_start = five_end
        .saturating_sub(587 * 300)
        .max(five_end.saturating_sub(client.max_window_seconds()));
    let daily_start = today_start.saturating_sub((daily_days - 1) * 86_400);
    let five_overflow_query = format!(
        "max_over_time(xp_metrics_replay_overflow{{{selector},stream=\"traffic\"}}[{}s])",
        now.saturating_sub(five_start).max(60)
    );
    let daily_overflow_query = format!(
        "max_over_time(xp_metrics_replay_overflow{{{selector},stream=\"traffic\"}}[{}s])",
        now.saturating_sub(daily_start).max(60)
    );
    let (
        runtime_series,
        cycle_up,
        cycle_down,
        cycle_complete,
        last_sample,
        cycle_start,
        cycle_end,
        tracking_since,
        state,
        five_overflow,
        daily_overflow,
        cycle_up_timestamp,
        state_timestamp,
        runtime_events,
    ) = tokio::join!(
        query_range_chunked(client, &runtime_query, runtime_daily_start, now, 300),
        client.query_range(&cycle_up_query, now, now, 60),
        client.query_range(&cycle_down_query, now, now, 60),
        client.query_range(&cycle_complete_query, now, now, 60),
        client.query_range(&last_sample_query, now, now, 60),
        client.query_range(&cycle_start_query, now, now, 60),
        client.query_range(&cycle_end_query, now, now, 60),
        client.query_range(&tracking_since_query, now, now, 60),
        client.query_range(&state_query, now, now, 60),
        client.query_range(&five_overflow_query, now, now, 60),
        client.query_range(&daily_overflow_query, now, now, 60),
        client.query_range(&cycle_up_timestamp_query, now, now, 60),
        client.query_range(&state_timestamp_query, now, now, 60),
        query_range_chunked(client, &event_query, runtime_event_start, now, 60),
    );
    let runtime_series = runtime_series?;
    let runtime_event_series = runtime_events?;
    let (daily_component_status, events) = runtime_history_views(
        &runtime_series,
        &runtime_event_series,
        runtime_daily_start,
        runtime_event_start,
        today_start,
    );
    let five_overflow =
        metric_value(&five_overflow.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let daily_overflow =
        metric_value(&daily_overflow.map_err(api_error)?).is_some_and(|value| value >= 0.5);

    let five_data =
        fetch_traffic_window(client, &selector, five_start, five_end, 300, false).await?;
    let mut five_timestamps = BTreeSet::new();
    five_timestamps.extend(five_data.up.keys().copied());
    five_timestamps.extend(five_data.down.keys().copied());
    five_timestamps.extend(five_data.complete.keys().copied());
    five_timestamps.extend(five_data.observed.keys().copied());
    let mut five_minute = five_timestamps
        .into_iter()
        .map(|timestamp| {
            let present = five_data.up.contains_key(&timestamp)
                || five_data.down.contains_key(&timestamp)
                || five_data.complete.contains_key(&timestamp)
                || five_data
                    .observed
                    .get(&timestamp)
                    .is_some_and(|value| *value > 0.0);
            NodeTrafficBucket {
                start_at: rfc3339(timestamp),
                end_at: rfc3339(timestamp.saturating_add(300)),
                uplink_bytes: five_data
                    .up
                    .get(&timestamp)
                    .copied()
                    .filter(|value| *value >= 0.0)
                    .map(|value| value.round() as u64),
                downlink_bytes: five_data
                    .down
                    .get(&timestamp)
                    .copied()
                    .filter(|value| *value >= 0.0)
                    .map(|value| value.round() as u64),
                complete: present
                    && five_data
                        .complete
                        .get(&timestamp)
                        .is_some_and(|value| *value >= 0.5),
                warnings: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    let mut daily_data = fetch_traffic_window(
        client,
        &selector,
        daily_start,
        today_start.saturating_sub(86_400),
        86_400,
        true,
    )
    .await?;
    let current_day = fetch_current_day_traffic(client, &selector, now).await?;
    merge_traffic_data(&mut daily_data, current_day);
    let mut daily_timestamps = BTreeSet::new();
    daily_timestamps.extend(daily_data.up.keys().copied());
    daily_timestamps.extend(daily_data.down.keys().copied());
    daily_timestamps.extend(daily_data.complete.keys().copied());
    daily_timestamps.extend(daily_data.observed.keys().copied());
    let mut daily_updated_at = BTreeMap::new();
    let mut daily = daily_timestamps
        .into_iter()
        .map(|timestamp| {
            let present = daily_data.up.contains_key(&timestamp)
                || daily_data.down.contains_key(&timestamp)
                || daily_data.complete.contains_key(&timestamp)
                || daily_data
                    .observed
                    .get(&timestamp)
                    .is_some_and(|value| *value > 0.0);
            let observed = daily_data
                .observed
                .get(&timestamp)
                .copied()
                .unwrap_or(0.0)
                .round() as u32;
            let expected = if timestamp == today_start {
                expected_closed_5m_buckets(now, timestamp)
            } else {
                288
            };
            let start_at = rfc3339(timestamp);
            let date = start_at[..10].to_string();
            daily_updated_at.insert(
                date.clone(),
                if timestamp == today_start {
                    now
                } else {
                    timestamp.saturating_add(86_400)
                },
            );
            let complete = if timestamp == today_start && expected == 0 {
                true
            } else {
                present
                    && expected > 0
                    && observed >= expected
                    && daily_data
                        .complete
                        .get(&timestamp)
                        .is_some_and(|value| *value >= 0.5)
            };
            NodeTrafficDailyBucket {
                date,
                uplink_bytes: daily_data
                    .up
                    .get(&timestamp)
                    .copied()
                    .filter(|value| *value >= 0.0)
                    .map(|value| value.round() as u64),
                downlink_bytes: daily_data
                    .down
                    .get(&timestamp)
                    .copied()
                    .filter(|value| *value >= 0.0)
                    .map(|value| value.round() as u64),
                complete,
                warnings: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    let daily_traffic = daily
        .iter()
        .filter_map(|bucket| {
            Some(NodeHistoryDailyTraffic {
                date: bucket.date.clone(),
                uplink_bytes: bucket.uplink_bytes?,
                downlink_bytes: bucket.downlink_bytes?,
                updated_at: rfc3339(daily_updated_at.get(&bucket.date).copied().unwrap_or(now)),
            })
        })
        .collect::<Vec<_>>();
    let cycle_up_series = cycle_up.map_err(api_error)?;
    let cycle_up_timestamp = cycle_up_timestamp.map_err(api_error)?;
    let selected_cycle_up = newest_series_by_timestamp(&cycle_up_series, &cycle_up_timestamp);
    let cycle_labels = selected_cycle_up.map(|series| &series.labels);
    let cycle_mode = cycle_labels
        .and_then(|labels| labels.get("mode").cloned())
        .unwrap_or_else(|| "monthly".to_string());
    let cycle_value = |series: &[MatrixSeries]| {
        cycle_labels
            .and_then(|labels| matching_series_value(series, labels))
            .or_else(|| metric_value(series))
    };
    let cycle_down_series = cycle_down.map_err(api_error)?;
    let cycle_down = cycle_value(&cycle_down_series).map(|value| value.round() as u64);
    let cycle_complete =
        cycle_value(&cycle_complete.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let last_sample_at =
        metric_value(&last_sample.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let cycle_start_at =
        cycle_value(&cycle_start.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let cycle_end_at =
        cycle_value(&cycle_end.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let tracking_since =
        cycle_value(&tracking_since.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let mut cycle = selected_cycle_up
        .and_then(|series| series.values.last().map(|(_, value)| *value))
        .map(|value| value.round() as u64)
        .or_else(|| metric_value(&cycle_up_series).map(|value| value.round() as u64))
        .zip(cycle_down)
        .zip(cycle_start_at.zip(cycle_end_at))
        .zip(tracking_since)
        .map(
            |(((uplink_bytes, downlink_bytes), (start_at, end_at)), tracking_since)| {
                TrafficCycleAccumulator {
                    mode: cycle_mode,
                    start_at,
                    end_at,
                    uplink_bytes,
                    downlink_bytes,
                    complete: cycle_complete,
                    tracking_since,
                    warnings: Vec::new(),
                }
            },
        );
    let cycle_overflow = if let Some(cycle) = cycle.as_ref() {
        let cycle_start = parse_rfc3339_unix(&cycle.start_at).unwrap_or(now);
        let query = format!(
            "max_over_time(xp_metrics_replay_overflow{{{selector},stream=\"traffic\"}}[{}s])",
            now.saturating_sub(cycle_start)
                .min(client.max_window_seconds())
                .max(60)
        );
        let series = client
            .query_range(&query, now, now, 60)
            .await
            .map_err(api_error)?;
        metric_value(&series).is_some_and(|value| value >= 0.5)
    } else {
        false
    };
    if five_overflow {
        mark_five_minute_replay_overflow(&mut five_minute);
    }
    if daily_overflow {
        mark_daily_replay_overflow(&mut daily);
    }
    if cycle_overflow {
        mark_cycle_replay_overflow(&mut cycle);
    }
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
        sampling,
        user_traffic_users: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_auto_prefers_minute_then_fifteen_then_hour() {
        assert_eq!(resolution_for(60 * 60, None), "1m");
        assert_eq!(resolution_for(7 * 24 * 60 * 60, None), "15m");
        assert_eq!(resolution_for(15 * 24 * 60 * 60, None), "15m");
        assert_eq!(resolution_for(60 * 24 * 60 * 60, None), "1h");
        assert_eq!(resolution_for(60, Some("15m")), "15m");
    }

    #[test]
    fn runtime_history_carries_components_and_uses_original_timestamps() {
        let day0 = 1_765_000_000_i64.div_euclid(86_400) * 86_400;
        let day1 = day0 + 86_400;
        let series = vec![
            MatrixSeries {
                labels: BTreeMap::from([
                    ("component".to_string(), "xp".to_string()),
                    ("status".to_string(), "up".to_string()),
                ]),
                values: vec![((day0 + 300) as f64, (day0 + 60) as f64)],
            },
            MatrixSeries {
                labels: BTreeMap::from([
                    ("component".to_string(), "xp".to_string()),
                    ("status".to_string(), "down".to_string()),
                ]),
                values: vec![((day0 + 600) as f64, (day0 + 120) as f64)],
            },
            MatrixSeries {
                labels: BTreeMap::from([
                    ("component".to_string(), "xray".to_string()),
                    ("status".to_string(), "up".to_string()),
                ]),
                values: vec![((day0 + 300) as f64, (day0 + 60) as f64)],
            },
            MatrixSeries {
                labels: BTreeMap::from([
                    ("component".to_string(), "xray".to_string()),
                    ("status".to_string(), "up".to_string()),
                ]),
                values: vec![((day1 + 300) as f64, (day1 + 60) as f64)],
            },
        ];
        let (daily, events) = runtime_history_views(&series, &[], day0, day0, day1);
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].date, rfc3339(day0)[..10].to_string());
        assert_eq!(daily[0].components.len(), 2);
        assert!(daily[0].components.iter().any(|component| {
            component.component == RuntimeComponent::Xp
                && component.status == RuntimeStatus::Down
                && component.observed_at == rfc3339(day0 + 120)
        }));
        assert_eq!(daily[1].date, rfc3339(day1)[..10].to_string());
        assert_eq!(daily[1].components.len(), 1);
        assert!(daily[1].components.iter().any(|component| {
            component.component == RuntimeComponent::Xray
                && component.status == RuntimeStatus::Up
                && component.observed_at == rfc3339(day1 + 60)
        }));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].occurred_at, rfc3339(day0 + 120));
        assert_eq!(events[0].from_status, Some(RuntimeStatus::Up));
        assert_eq!(events[0].to_status, Some(RuntimeStatus::Down));
    }

    #[test]
    fn traffic_replay_overflow_marks_each_view_independently() {
        let mut five_minute = vec![NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000400000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        }];
        let mut daily = vec![NodeTrafficDailyBucket {
            date: "2024-01-01".to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        }];
        let mut cycle = Some(TrafficCycleAccumulator {
            mode: "monthly".to_string(),
            start_at: xp_test_fixtures::baseline_timestamp().to_string(),
            end_at: xp_test_fixtures::recent_timestamp().to_string(),
            uplink_bytes: 1,
            downlink_bytes: 1,
            complete: true,
            tracking_since: xp_test_fixtures::baseline_timestamp().to_string(),
            warnings: Vec::new(),
        });
        mark_five_minute_replay_overflow(&mut five_minute);
        assert!(!five_minute[0].complete);
        assert!(daily[0].complete);
        assert!(cycle.as_ref().unwrap().complete);
        assert!(
            five_minute[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("overflow"))
        );
        mark_daily_replay_overflow(&mut daily);
        assert!(!daily[0].complete);
        assert!(!daily[0].warnings.is_empty());
        assert!(cycle.as_ref().unwrap().complete);
        mark_cycle_replay_overflow(&mut cycle);
        assert!(!cycle.as_ref().unwrap().complete);
        assert!(
            cycle
                .as_ref()
                .unwrap()
                .warnings
                .iter()
                .any(|warning| warning.contains("overflow"))
        );
    }

    #[test]
    fn runtime_event_observations_expands_all_range_samples() {
        let first = 1_765_000_000_i64;
        let second = first + 300;
        let series = vec![MatrixSeries {
            labels: BTreeMap::from([
                ("component".to_string(), "xray".to_string()),
                ("kind".to_string(), "restart_requested".to_string()),
                ("status".to_string(), "up".to_string()),
            ]),
            values: vec![(first as f64, first as f64), (second as f64, second as f64)],
        }];
        let events = runtime_event_observations(&series);
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .any(|event| event.occurred_at == rfc3339(first))
        );
        assert!(
            events
                .iter()
                .any(|event| event.occurred_at == rfc3339(second))
        );
    }

    #[test]
    fn recording_rule_templates_cover_required_resolutions() {
        let rules =
            include_str!("../../../docs/specs/prometheus-history/contracts/recording-rules.yaml");
        for rule in [
            "xp:resource_minute_last:5m",
            "xp:resource_minute_last:15m",
            "xp:resource_minute_last:1h",
            "xp:resource_minute_last:1d",
            "xp:traffic_uplink_bytes:5m",
            "xp:traffic_uplink_bytes:15m",
            "xp:traffic_uplink_bytes:1h",
            "xp:traffic_uplink_bytes:1d",
            "xp:tcp_connections_min:5m",
            "xp:tcp_connections_min:15m",
            "xp:tcp_connections_min:1h",
            "xp:tcp_connections_min:1d",
            "xp:tcp_connections_class_min:5m",
            "xp:tcp_connections_class_min:15m",
            "xp:tcp_connections_class_min:1h",
            "xp:tcp_connections_class_min:1d",
            "xp:tcp_connections_class_count:1d",
            "xp:service_monitor_executed:5m",
            "xp:service_monitor_executed:15m",
            "xp:service_monitor_executed:1h",
            "xp:service_monitor_executed:1d",
            "xp:service_monitor_success:5m",
            "xp:service_monitor_success:15m",
            "xp:service_monitor_success:1h",
            "xp:service_monitor_success:1d",
            "xp:service_monitor_expected_slots:5m",
            "xp:service_monitor_expected_slots:15m",
            "xp:service_monitor_expected_slots:1h",
            "xp:service_monitor_expected_slots:1d",
        ] {
            assert!(rules.contains(rule), "missing {rule}");
        }
        assert!(
            !rules
                .lines()
                .any(|line| line.trim_start().starts_with("query_offset:"))
        );
        assert!(rules.contains("[5m] offset 2m"));
        assert!(rules.contains("[5m] offset 1m"));
        assert!(rules.contains("max by (monitor_id, cluster)"));
        assert!(rules.contains("[4m:60s]"));
        assert!(rules.contains("[14m:60s]"));
        assert!(rules.contains("[59m:60s]"));
        assert!(rules.contains("[23h59m:60s]"));
        assert!(rules.contains("sum by (monitor_id, cluster)"));
        assert!(!rules.lines().any(|line| {
            line.trim_start()
                .starts_with("expr: count_over_time(xp_service_monitor_result")
        }));
    }

    #[test]
    fn label_escape_quotes_backslashes_and_quotes() {
        assert_eq!(label_escape("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }

    #[test]
    fn newest_series_uses_underlying_timestamp() {
        let old_series_labels = BTreeMap::from([
            (
                "__name__".to_string(),
                "xp_traffic_source_state".to_string(),
            ),
            ("state".to_string(), "unavailable".to_string()),
            ("source".to_string(), "xray".to_string()),
        ]);
        let new_series_labels = BTreeMap::from([
            (
                "__name__".to_string(),
                "xp_traffic_source_state".to_string(),
            ),
            ("state".to_string(), "active".to_string()),
            ("source".to_string(), "xray".to_string()),
        ]);
        let old_timestamp_labels = BTreeMap::from([
            ("state".to_string(), "unavailable".to_string()),
            ("source".to_string(), "xray".to_string()),
        ]);
        let new_timestamp_labels = BTreeMap::from([
            ("state".to_string(), "active".to_string()),
            ("source".to_string(), "xray".to_string()),
        ]);
        let series = vec![
            MatrixSeries {
                labels: old_series_labels,
                values: vec![(100.0, 1.0)],
            },
            MatrixSeries {
                labels: new_series_labels,
                values: vec![(100.0, 1.0)],
            },
        ];
        let timestamps = vec![
            MatrixSeries {
                labels: old_timestamp_labels,
                values: vec![(100.0, 50.0)],
            },
            MatrixSeries {
                labels: new_timestamp_labels,
                values: vec![(100.0, 90.0)],
            },
        ];
        let selected = newest_series_by_timestamp(&series, &timestamps).unwrap();
        assert_eq!(selected.labels["state"], "active");
    }

    #[test]
    fn matching_series_value_ignores_metric_name() {
        let labels = BTreeMap::from([
            (
                "__name__".to_string(),
                "xp_traffic_cycle_uplink_bytes_total".to_string(),
            ),
            ("mode".to_string(), "monthly".to_string()),
        ]);
        let series = vec![MatrixSeries {
            labels: BTreeMap::from([
                (
                    "__name__".to_string(),
                    "xp_traffic_cycle_downlink_bytes_total".to_string(),
                ),
                ("mode".to_string(), "monthly".to_string()),
            ]),
            values: vec![(100.0, 2000.0)],
        }];
        assert_eq!(matching_series_value(&series, &labels), Some(2000.0));
    }
}
