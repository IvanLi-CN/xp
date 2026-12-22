//! Prometheus history exporters and the bounded node-local replay state.
//!
//! The renderers here publish closed observation buckets with explicit timestamps and quality
//! series. They read only in-memory snapshots or small local state; none of them queries SQLite
//! history.

use std::{collections::BTreeMap, path::PathBuf};

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use super::{family, sample, sample_f64, sample_f64_with_timestamp, sample_with_timestamp};
use crate::{
    node_history::NodeTrafficRollupSnapshot,
    node_runtime::LocalNodeRuntimeSnapshot,
    resource_monitoring::ResourceRollup,
    traffic_source::{SamplingState, TrafficSampling},
};

/// Node-local replay watermark for closed observation buckets.
///
/// The first release assumes one active Prometheus scraper per target. A scrape that reaches the
/// exporter advances the watermark; a scrape that never reaches it leaves the missed buckets
/// selected for the next response. Prometheus stores their original timestamps.
#[derive(Debug, Default)]
pub struct MetricsReplayState {
    path: Option<PathBuf>,
    last_resource_bucket: i64,
    resource_rollups: Vec<ResourceRollup>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedReplayState {
    last_resource_bucket: i64,
    resource_rollups: Vec<ResourceRollup>,
}

impl MetricsReplayState {
    pub fn load(path: PathBuf) -> Self {
        let parsed = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PersistedReplayState>(&bytes).ok());
        let mut state = Self {
            path: Some(path),
            last_resource_bucket: parsed
                .as_ref()
                .map_or(0, |state| state.last_resource_bucket),
            resource_rollups: parsed.map_or_else(Vec::new, |state| state.resource_rollups),
        };
        state.resource_rollups.truncate(61);
        state
    }

    pub fn take_new_resource_rollups(&mut self, rollups: &[ResourceRollup]) -> Vec<ResourceRollup> {
        let mut merged = BTreeMap::new();
        for rollup in self.resource_rollups.iter().chain(rollups.iter()) {
            merged.insert(rollup.bucket_start_unix_seconds, rollup.clone());
        }
        let mut combined = merged.into_values().collect::<Vec<_>>();
        if combined.len() > 61 {
            combined.drain(..combined.len() - 61);
        }
        self.resource_rollups = combined;
        let selected = self
            .resource_rollups
            .iter()
            .filter(|rollup| rollup.bucket_start_unix_seconds > self.last_resource_bucket)
            .cloned()
            .collect::<Vec<_>>();
        if let Some(last) = selected
            .last()
            .map(|rollup| rollup.bucket_start_unix_seconds)
        {
            self.last_resource_bucket = last;
        }
        if !selected.is_empty() {
            self.persist();
        }
        selected
    }

    fn persist(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let payload = PersistedReplayState {
            last_resource_bucket: self.last_resource_bucket,
            resource_rollups: self.resource_rollups.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&payload) else {
            return;
        };
        let temporary = path.with_extension("json.tmp");
        if std::fs::write(&temporary, bytes).is_ok() {
            let _ = std::fs::rename(&temporary, path);
        }
    }
}

/// Render closed resource minute rollups with their original observation timestamps.
pub fn render_resource_rollups(out: &mut String, rollups: &[ResourceRollup]) {
    if rollups.is_empty() {
        return;
    }
    family(
        out,
        "xp_resource_samples_expected",
        "Expected samples in one closed resource minute bucket.",
    );
    for rollup in rollups {
        sample_with_timestamp(
            out,
            "xp_resource_samples_expected",
            &[],
            rollup.expected_samples,
            rollup.bucket_start_unix_seconds.saturating_mul(1_000),
        );
    }
    family(
        out,
        "xp_resource_samples_captured",
        "Captured samples in one closed resource minute bucket.",
    );
    for rollup in rollups {
        sample_with_timestamp(
            out,
            "xp_resource_samples_captured",
            &[],
            rollup.captured_samples,
            rollup.bucket_start_unix_seconds.saturating_mul(1_000),
        );
    }
    let mut rows = Vec::new();
    for rollup in rollups {
        for (metric, value) in &rollup.values {
            for (stat, value) in [
                ("min", value.min),
                ("mean", value.mean),
                ("max", value.max),
                ("last", value.last),
            ] {
                if let Some(value) = value {
                    rows.push((
                        rollup.bucket_start_unix_seconds,
                        metric.as_str(),
                        stat,
                        value,
                    ));
                }
            }
        }
    }
    if rows.is_empty() {
        return;
    }
    rows.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(right.1))
            .then_with(|| left.2.cmp(right.2))
    });
    family(
        out,
        "xp_resource_minute",
        "Closed resource minute rollup values; stat is min, mean, max or last.",
    );
    for (bucket, metric, stat, value) in rows {
        sample_f64_with_timestamp(
            out,
            "xp_resource_minute",
            &[("metric", metric), ("stat", stat)],
            value,
            bucket.saturating_mul(1_000),
        );
    }
}

/// Render the current runtime component status so Prometheus keeps the state timeline.
pub fn render_runtime_status(out: &mut String, runtime: &LocalNodeRuntimeSnapshot) {
    family(
        out,
        "xp_runtime_component_status",
        "Current status of one managed runtime component; one series per component and status.",
    );
    let mut components = runtime.components.iter().collect::<Vec<_>>();
    components.sort_by_key(|component| component.component.as_str());
    for component in components {
        sample(
            out,
            "xp_runtime_component_status",
            &[
                ("component", component.component.as_str()),
                ("status", component.status.as_str()),
            ],
            1,
        );
    }
    family(
        out,
        "xp_runtime_summary_status",
        "Current summary status of the node runtime.",
    );
    sample(
        out,
        "xp_runtime_summary_status",
        &[("status", runtime.summary.status.as_str())],
        1,
    );
}

#[derive(Debug, Clone)]
pub struct EndpointProbePoint {
    pub endpoint_id: String,
    pub ok: bool,
    pub skipped: bool,
    pub latency_ms: Option<u32>,
    pub checked_at_unix_seconds: i64,
}

/// Render the latest Endpoint Probe sample per endpoint, stamped at its observation time.
pub fn render_endpoint_probe_metrics(out: &mut String, points: &[EndpointProbePoint]) {
    if points.is_empty() {
        return;
    }
    family(
        out,
        "xp_endpoint_probe_success",
        "Whether the latest endpoint probe succeeded and was not skipped.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_endpoint_probe_success",
            &[("endpoint_id", point.endpoint_id.as_str())],
            u8::from(point.ok && !point.skipped),
            point.checked_at_unix_seconds.saturating_mul(1_000),
        );
    }
    family(
        out,
        "xp_endpoint_probe_skipped",
        "Whether the latest endpoint probe was intentionally skipped.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_endpoint_probe_skipped",
            &[("endpoint_id", point.endpoint_id.as_str())],
            u8::from(point.skipped),
            point.checked_at_unix_seconds.saturating_mul(1_000),
        );
    }
    if points.iter().any(|point| point.latency_ms.is_some()) {
        family(
            out,
            "xp_endpoint_probe_latency_ms",
            "Latest endpoint probe latency in milliseconds.",
        );
        for point in points {
            if let Some(latency_ms) = point.latency_ms {
                sample_with_timestamp(
                    out,
                    "xp_endpoint_probe_latency_ms",
                    &[("endpoint_id", point.endpoint_id.as_str())],
                    latency_ms,
                    point.checked_at_unix_seconds.saturating_mul(1_000),
                );
            }
        }
    }
    family(
        out,
        "xp_endpoint_probe_checked_timestamp_seconds",
        "Unix time when the latest endpoint probe was checked.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_endpoint_probe_checked_timestamp_seconds",
            &[("endpoint_id", point.endpoint_id.as_str())],
            point.checked_at_unix_seconds,
            point.checked_at_unix_seconds.saturating_mul(1_000),
        );
    }
}

#[derive(Debug, Clone)]
pub struct ServiceMonitorPoint {
    pub monitor_id: String,
    pub result: String,
    pub latency_ms: Option<u32>,
    pub observed_at_unix_seconds: i64,
    pub slot_unix_seconds: i64,
    pub expected_observers: u32,
}

/// Render the current locally evaluated Resource Alerts with bounded labels.
pub fn render_resource_alerts(
    out: &mut String,
    alerts: &[crate::resource_monitoring::ResourceAlert],
) {
    if alerts.is_empty() {
        return;
    }
    family(
        out,
        "xp_resource_alert",
        "Currently active locally evaluated resource alert.",
    );
    for alert in alerts {
        sample_with_timestamp(
            out,
            "xp_resource_alert",
            &[
                ("metric", alert.metric.as_str()),
                ("scope", alert.scope.as_str()),
                ("severity", alert.severity.as_str()),
            ],
            1,
            alert.latest_bucket_start_unix_seconds.saturating_mul(1_000),
        );
    }
    family(
        out,
        "xp_resource_alert_opened_timestamp_seconds",
        "Unix time when the active resource alert opened.",
    );
    for alert in alerts {
        let opened = chrono::DateTime::parse_from_rfc3339(&alert.opened_at)
            .map(|value| value.timestamp())
            .unwrap_or(alert.latest_bucket_start_unix_seconds);
        sample_with_timestamp(
            out,
            "xp_resource_alert_opened_timestamp_seconds",
            &[
                ("metric", alert.metric.as_str()),
                ("scope", alert.scope.as_str()),
                ("severity", alert.severity.as_str()),
            ],
            opened,
            alert.latest_bucket_start_unix_seconds.saturating_mul(1_000),
        );
    }
}

/// Render the latest Service Monitor observation per monitor, stamped at its observation time.
pub fn render_service_monitor_metrics(out: &mut String, points: &[ServiceMonitorPoint]) {
    if points.is_empty() {
        return;
    }
    family(
        out,
        "xp_service_monitor_result",
        "Latest Service Monitor observation outcome.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_service_monitor_result",
            &[
                ("monitor_id", point.monitor_id.as_str()),
                ("result", point.result.as_str()),
            ],
            1,
            point.observed_at_unix_seconds.saturating_mul(1_000),
        );
    }
    if points.iter().any(|point| point.latency_ms.is_some()) {
        family(
            out,
            "xp_service_monitor_latency_ms",
            "Latest Service Monitor observation latency in milliseconds.",
        );
        for point in points {
            if let Some(latency_ms) = point.latency_ms {
                sample_with_timestamp(
                    out,
                    "xp_service_monitor_latency_ms",
                    &[("monitor_id", point.monitor_id.as_str())],
                    latency_ms,
                    point.observed_at_unix_seconds.saturating_mul(1_000),
                );
            }
        }
    }
    family(
        out,
        "xp_service_monitor_observed_timestamp_seconds",
        "Unix time when the latest Service Monitor observation was recorded.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_service_monitor_observed_timestamp_seconds",
            &[("monitor_id", point.monitor_id.as_str())],
            point.observed_at_unix_seconds,
            point.observed_at_unix_seconds.saturating_mul(1_000),
        );
    }
    family(
        out,
        "xp_service_monitor_slot_timestamp_seconds",
        "Unix time of the UTC slot covered by the latest Service Monitor observation.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_service_monitor_slot_timestamp_seconds",
            &[("monitor_id", point.monitor_id.as_str())],
            point.slot_unix_seconds,
            point.observed_at_unix_seconds.saturating_mul(1_000),
        );
    }
    family(
        out,
        "xp_service_monitor_expected_observers",
        "Expected observers for the latest Service Monitor observation slot.",
    );
    for point in points {
        sample_with_timestamp(
            out,
            "xp_service_monitor_expected_observers",
            &[("monitor_id", point.monitor_id.as_str())],
            point.expected_observers,
            point.observed_at_unix_seconds.saturating_mul(1_000),
        );
    }
}

pub fn render_traffic_history(
    out: &mut String,
    traffic: Option<&NodeTrafficRollupSnapshot>,
    sampling: Option<&TrafficSampling>,
) {
    if let Some(sampling) = sampling {
        let state = match sampling.state {
            SamplingState::Active => "active",
            SamplingState::Unavailable => "unavailable",
            SamplingState::Unsupported => "unsupported",
        };
        family(
            out,
            "xp_traffic_source_state",
            "Current Traffic Source sampling state.",
        );
        sample_f64(out, "xp_traffic_source_state", &[("state", state)], 1.0);
    }
    let Some(traffic) = traffic else {
        return;
    };
    if let Some(last_sample_at) = traffic
        .last_sample_at
        .as_deref()
        .and_then(parse_rfc3339_unix)
    {
        family(
            out,
            "xp_traffic_last_sample_timestamp_seconds",
            "Unix time of the most recent traffic sample.",
        );
        sample_with_timestamp(
            out,
            "xp_traffic_last_sample_timestamp_seconds",
            &[],
            last_sample_at,
            last_sample_at.saturating_mul(1_000),
        );
        if let Some(cycle) = &traffic.cycle {
            family(
                out,
                "xp_traffic_cycle_uplink_bytes_total",
                "Current traffic cycle uplink bytes.",
            );
            sample_with_timestamp(
                out,
                "xp_traffic_cycle_uplink_bytes_total",
                &[("mode", cycle.mode.as_str())],
                cycle.uplink_bytes,
                last_sample_at.saturating_mul(1_000),
            );
            family(
                out,
                "xp_traffic_cycle_downlink_bytes_total",
                "Current traffic cycle downlink bytes.",
            );
            sample_with_timestamp(
                out,
                "xp_traffic_cycle_downlink_bytes_total",
                &[("mode", cycle.mode.as_str())],
                cycle.downlink_bytes,
                last_sample_at.saturating_mul(1_000),
            );
            family(
                out,
                "xp_traffic_cycle_complete",
                "Whether the current traffic cycle has complete coverage.",
            );
            sample_with_timestamp(
                out,
                "xp_traffic_cycle_complete",
                &[("mode", cycle.mode.as_str())],
                u8::from(cycle.complete),
                last_sample_at.saturating_mul(1_000),
            );
        }
    }
    let mut buckets = traffic
        .five_minute
        .iter()
        .filter_map(|bucket| {
            let start = parse_rfc3339_unix(&bucket.start_at)?;
            Some((start, bucket))
        })
        .collect::<Vec<_>>();
    buckets.sort_by_key(|(start, _)| *start);
    if buckets.is_empty() {
        return;
    }
    family(
        out,
        "xp_traffic_uplink_bytes_delta",
        "Uplink bytes observed in one 5-minute traffic bucket.",
    );
    for (start, bucket) in &buckets {
        if let Some(value) = bucket.uplink_bytes {
            sample_with_timestamp(
                out,
                "xp_traffic_uplink_bytes_delta",
                &[("resolution", "5m")],
                value,
                start.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_traffic_downlink_bytes_delta",
        "Downlink bytes observed in one 5-minute traffic bucket.",
    );
    for (start, bucket) in &buckets {
        if let Some(value) = bucket.downlink_bytes {
            sample_with_timestamp(
                out,
                "xp_traffic_downlink_bytes_delta",
                &[("resolution", "5m")],
                value,
                start.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_traffic_bucket_complete",
        "Whether one 5-minute traffic bucket has complete coverage.",
    );
    for (start, bucket) in &buckets {
        sample_with_timestamp(
            out,
            "xp_traffic_bucket_complete",
            &[("resolution", "5m")],
            u8::from(bucket.complete),
            start.saturating_mul(1_000),
        );
    }
}

/// Render the latest TCP connection minute without per-subject labels.
pub fn render_tcp_connection_minute(
    out: &mut String,
    minute: Option<&crate::tcp_connection_history::StoredMinute>,
) {
    let Some(minute) = minute else {
        return;
    };
    let timestamp_ms = minute.minute.timestamp().saturating_mul(1_000);
    family(
        out,
        "xp_tcp_connections_total",
        "Total TCP connections observed in the latest sampled minute.",
    );
    sample_with_timestamp(
        out,
        "xp_tcp_connections_total",
        &[],
        minute.total,
        timestamp_ms,
    );
    let mut classes = BTreeMap::<&str, u32>::new();
    for ((class, _subject), count) in &minute.counts {
        *classes.entry(class.as_str()).or_default() += *count;
    }
    family(
        out,
        "xp_tcp_connections_class",
        "TCP connections by connection class in the latest sampled minute.",
    );
    for (class, count) in classes {
        sample_with_timestamp(
            out,
            "xp_tcp_connections_class",
            &[("class", class)],
            count,
            timestamp_ms,
        );
    }
    family(
        out,
        "xp_tcp_connections_truncated",
        "Whether the latest TCP connection sample was truncated.",
    );
    sample_with_timestamp(
        out,
        "xp_tcp_connections_truncated",
        &[],
        u8::from(minute.truncated),
        timestamp_ms,
    );
    family(
        out,
        "xp_tcp_connections_partial",
        "Whether the latest TCP connection sample is partial.",
    );
    sample_with_timestamp(
        out,
        "xp_tcp_connections_partial",
        &[],
        u8::from(minute.partial),
        timestamp_ms,
    );
}

/// Render node-level inbound unique IP counts and online-stat availability.
pub fn render_inbound_ip_history(
    out: &mut String,
    samples: &[crate::inbound_ip_usage::InboundIpUsageSeriesPoint],
    online_stats_unavailable: bool,
) {
    if !samples.is_empty() {
        family(
            out,
            "xp_inbound_unique_ips",
            "Unique inbound client IPs observed in one minute.",
        );
        for sample in samples {
            let Some(timestamp) = parse_rfc3339_unix(&sample.minute) else {
                continue;
            };
            sample_with_timestamp(
                out,
                "xp_inbound_unique_ips",
                &[],
                sample.count,
                timestamp.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_inbound_online_stats_available",
        "Whether the inbound online-stat source is readable.",
    );
    sample_f64(
        out,
        "xp_inbound_online_stats_available",
        &[],
        f64::from(u8::from(!online_stats_unavailable)),
    );
}

fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.timestamp())
}
