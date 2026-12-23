use super::*;
use crate::node_history::{
    NodeHistoryComponentDayStatus, NodeHistoryComponentStatusEvent,
    NodeHistoryDailyComponentStatus, NodeHistoryDailyTraffic, NodeHistorySnapshot,
    NodeTrafficBucket, NodeTrafficDailyBucket, NodeTrafficRollupSnapshot, TrafficCycleAccumulator,
};
use crate::node_runtime::{RuntimeComponent, RuntimeStatus};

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

pub(crate) async fn node_history_snapshot(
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
    let daily_up =
        format!("sum_over_time(xp_traffic_uplink_bytes_delta{{{selector}}}[1d] offset 1s)");
    let daily_down =
        format!("sum_over_time(xp_traffic_downlink_bytes_delta{{{selector}}}[1d] offset 1s)");
    let daily_complete =
        format!("min_over_time(xp_traffic_bucket_complete{{{selector}}}[1d] offset 1s)");
    let cycle_up_query = format!("xp_traffic_cycle_uplink_bytes_total{{{selector}}}");
    let cycle_down_query = format!("xp_traffic_cycle_downlink_bytes_total{{{selector}}}");
    let cycle_complete_query = format!("xp_traffic_cycle_complete{{{selector}}}");
    let last_sample_query = format!("xp_traffic_last_sample_timestamp_seconds{{{selector}}}");
    let cycle_start_query = format!("xp_traffic_cycle_start_timestamp_seconds{{{selector}}}");
    let cycle_end_query = format!("xp_traffic_cycle_end_timestamp_seconds{{{selector}}}");
    let tracking_since_query =
        format!("xp_traffic_cycle_tracking_since_timestamp_seconds{{{selector}}}");
    let runtime_start = (now - 7 * 24 * 60 * 60) / 3600 * 3600;
    let runtime_end = now / 3600 * 3600;
    let five_start = (now - 24 * 60 * 60 + 299) / 300 * 300;
    let five_end = now / 300 * 300;
    let daily_start = (now - 31 * 24 * 60 * 60 + 86_399) / 86_400 * 86_400;
    let daily_end = now / 86_400 * 86_400;
    let daily_eval_start = daily_start.saturating_add(86_400);
    let daily_eval_end = daily_end.saturating_add(86_400);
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
        cycle_start,
        cycle_end,
        tracking_since,
    ) = tokio::join!(
        client.query_range(&runtime_query, runtime_start, runtime_end, 3600),
        client.query_range(&five_up, five_start, five_end, 300),
        client.query_range(&five_down, five_start, five_end, 300),
        client.query_range(&five_complete, five_start, five_end, 300),
        client.query_range(&daily_up, daily_eval_start, daily_eval_end, 86_400),
        client.query_range(&daily_down, daily_eval_start, daily_eval_end, 86_400),
        client.query_range(&daily_complete, daily_eval_start, daily_eval_end, 86_400),
        client.query_range(&cycle_up_query, now, now, 60),
        client.query_range(&cycle_down_query, now, now, 60),
        client.query_range(&cycle_complete_query, now, now, 60),
        client.query_range(&last_sample_query, now, now, 60),
        client.query_range(&cycle_start_query, now, now, 60),
        client.query_range(&cycle_end_query, now, now, 60),
        client.query_range(&tracking_since_query, now, now, 60),
    );
    let runtime_series = runtime.map_err(api_error)?;
    let five_up = series_values(&five_up.map_err(api_error)?);
    let five_down = series_values(&five_down.map_err(api_error)?);
    let five_complete = series_values(&five_complete.map_err(api_error)?);
    let shift_daily = |series: Result<Vec<MatrixSeries>, PrometheusQueryError>| {
        Ok::<_, ApiError>(
            series_values(&series.map_err(api_error)?)
                .into_iter()
                .map(|(timestamp, value)| (timestamp.saturating_sub(86_400), value))
                .collect::<BTreeMap<_, _>>(),
        )
    };
    let daily_up = shift_daily(daily_up)?;
    let daily_down = shift_daily(daily_down)?;
    let daily_complete = shift_daily(daily_complete)?;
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
        .filter_map(|bucket| {
            Some(NodeHistoryDailyTraffic {
                date: bucket.date.clone(),
                uplink_bytes: bucket.uplink_bytes?,
                downlink_bytes: bucket.downlink_bytes?,
                updated_at: rfc3339(now),
            })
        })
        .collect::<Vec<_>>();
    let cycle_up = metric_value(&cycle_up.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_down =
        metric_value(&cycle_down.map_err(api_error)?).map(|value| value.round() as u64);
    let cycle_complete =
        metric_value(&cycle_complete.map_err(api_error)?).is_some_and(|value| value >= 0.5);
    let last_sample_at =
        metric_value(&last_sample.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let cycle_start_at =
        metric_value(&cycle_start.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let cycle_end_at =
        metric_value(&cycle_end.map_err(api_error)?).map(|value| rfc3339(value.round() as i64));
    let tracking_since = metric_value(&tracking_since.map_err(api_error)?)
        .map(|value| rfc3339(value.round() as i64));
    let cycle = cycle_up
        .zip(cycle_down)
        .zip(cycle_start_at.zip(cycle_end_at))
        .zip(tracking_since)
        .map(
            |(((uplink_bytes, downlink_bytes), (start_at, end_at)), tracking_since)| {
                TrafficCycleAccumulator {
                    mode: "monthly".to_string(),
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
        assert_eq!(resolution_for(7 * 24 * 60 * 60, None), "15m");
        assert_eq!(resolution_for(15 * 24 * 60 * 60, None), "15m");
        assert_eq!(resolution_for(60 * 24 * 60 * 60, None), "1h");
        assert_eq!(resolution_for(60, Some("15m")), "15m");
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
        ] {
            assert!(rules.contains(rule), "missing {rule}");
        }
    }

    #[test]
    fn label_escape_quotes_backslashes_and_quotes() {
        assert_eq!(label_escape("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }
}
