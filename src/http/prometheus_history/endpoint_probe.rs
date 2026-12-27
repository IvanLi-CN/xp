use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Timelike as _, Utc};

use super::super::{
    AdminEndpointProbeHistoryNode, AdminEndpointProbeHistoryResponse,
    AdminEndpointProbeHistorySlot, compute_latency_p50_p95_ms, probe_status_for_counts,
};
use super::{ApiError, PrometheusQueryClient, api_error, label_escape, rfc3339, series_by_label};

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

pub(crate) async fn endpoint_probe_history(
    client: &PrometheusQueryClient,
    cluster_id: &str,
    endpoint_id: &str,
    hours: usize,
    now: DateTime<Utc>,
    participants: &BTreeMap<String, BTreeSet<String>>,
) -> Result<AdminEndpointProbeHistoryResponse, ApiError> {
    let now_hour = now
        .with_minute(0)
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .unwrap_or(now);
    let start = (now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64)).timestamp();
    let end = now
        .timestamp()
        .div_euclid(60)
        .saturating_mul(60)
        .saturating_add(60);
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
    let mut samples_by_hour: BTreeMap<String, BTreeMap<String, ProbeSample>> = BTreeMap::new();
    for (node_id, values) in &checked {
        for (evaluation, checked_at) in values {
            if *checked_at <= 0.0 {
                continue;
            }
            let checked_unix = checked_at.round() as i64;
            let hour = hour_key_for(checked_unix);
            if !participants
                .get(&hour)
                .is_some_and(|nodes| nodes.contains(node_id))
            {
                continue;
            }
            let ok = success
                .get(node_id)
                .and_then(|values| values.get(evaluation))
                .is_some_and(|value| *value >= 0.5);
            let is_skipped = skipped
                .get(node_id)
                .and_then(|values| values.get(evaluation))
                .is_some_and(|value| *value >= 0.5);
            let latency_ms = if ok && !is_skipped {
                latency
                    .get(node_id)
                    .and_then(|values| values.get(evaluation))
                    .map(|value| value.max(0.0).round() as u32)
            } else {
                None
            };
            let checked_at = rfc3339(checked_unix);
            let entry = samples_by_hour.entry(hour).or_default();
            if entry
                .get(node_id)
                .is_some_and(|existing| existing.checked_at >= checked_at)
            {
                continue;
            }
            entry.insert(
                node_id.clone(),
                ProbeSample {
                    node_id: node_id.clone(),
                    ok,
                    skipped: is_skipped,
                    latency_ms,
                    checked_at,
                },
            );
        }
    }
    let mut slots = Vec::with_capacity(hours);
    for index in 0..hours {
        let hour_dt = now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64)
            + chrono::Duration::hours(index as i64);
        let hour = crate::endpoint_probe::format_hour_key(hour_dt);
        let participating_nodes = participants.get(&hour).map(BTreeSet::len).unwrap_or(0);
        let entries = samples_by_hour.remove(&hour).unwrap_or_default();
        let mut by_node = Vec::with_capacity(entries.len());
        for sample in entries.values() {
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
