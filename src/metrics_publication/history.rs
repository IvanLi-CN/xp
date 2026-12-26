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
    inbound_ip_usage::InboundIpUsageSeriesPoint,
    node_history::NodeTrafficRollupSnapshot,
    node_runtime::LocalNodeRuntimeSnapshot,
    resource_monitoring::{Capability, ResourceRollup},
    traffic_source::{SamplingState, TrafficSampling},
};

mod helpers;
use helpers::*;

const RESOURCE_REPLAY_BUCKETS: usize = 61;
const INBOUND_IP_REPLAY_MINUTES: usize = 60;
const TRAFFIC_REPLAY_BUCKETS: usize = 12;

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
    last_traffic_bucket: i64,
    last_inbound_ip_minute: i64,
    resource_overflow: bool,
    traffic_overflow: bool,
    inbound_ip_overflow: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedReplayState {
    #[serde(default)]
    last_resource_bucket: i64,
    #[serde(default)]
    resource_rollups: Vec<ResourceRollup>,
    #[serde(default)]
    last_traffic_bucket: i64,
    #[serde(default)]
    last_inbound_ip_minute: i64,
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
            resource_rollups: parsed
                .as_ref()
                .map_or_else(Vec::new, |state| state.resource_rollups.clone()),
            last_traffic_bucket: parsed.as_ref().map_or(0, |state| state.last_traffic_bucket),
            last_inbound_ip_minute: parsed
                .as_ref()
                .map_or(0, |state| state.last_inbound_ip_minute),
            resource_overflow: false,
            traffic_overflow: false,
            inbound_ip_overflow: false,
        };
        if state.resource_rollups.len() > RESOURCE_REPLAY_BUCKETS {
            let drop = state.resource_rollups.len() - RESOURCE_REPLAY_BUCKETS;
            state.resource_overflow = state.resource_rollups[..drop]
                .iter()
                .any(|rollup| rollup.bucket_start_unix_seconds > state.last_resource_bucket);
            state.resource_rollups.drain(..drop);
        }
        state
    }

    pub fn take_new_resource_rollups(&mut self, rollups: &[ResourceRollup]) -> Vec<ResourceRollup> {
        let mut merged = BTreeMap::new();
        for rollup in self.resource_rollups.iter().chain(rollups.iter()) {
            merged.insert(rollup.bucket_start_unix_seconds, rollup.clone());
        }
        let mut combined = merged.into_values().collect::<Vec<_>>();
        let previous_last = self.last_resource_bucket;
        if combined.len() > RESOURCE_REPLAY_BUCKETS {
            let drop = combined.len() - RESOURCE_REPLAY_BUCKETS;
            if combined[..drop]
                .iter()
                .any(|rollup| rollup.bucket_start_unix_seconds > previous_last)
            {
                self.resource_overflow = true;
            }
            combined.drain(..drop);
        }
        self.resource_rollups = combined;
        let selected = self
            .resource_rollups
            .iter()
            .filter(|rollup| rollup.bucket_start_unix_seconds > self.last_resource_bucket)
            .cloned()
            .collect::<Vec<_>>();
        if previous_last > 0
            && selected.first().is_some_and(|rollup| {
                rollup.bucket_start_unix_seconds > previous_last.saturating_add(60)
            })
        {
            self.resource_overflow = true;
        }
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

    pub fn take_new_traffic_buckets(
        &mut self,
        traffic: Option<&NodeTrafficRollupSnapshot>,
    ) -> Option<NodeTrafficRollupSnapshot> {
        let traffic = traffic?;
        let mut buckets = traffic
            .five_minute
            .iter()
            .filter_map(|bucket| {
                let start = parse_rfc3339_unix(&bucket.start_at)?;
                (start > self.last_traffic_bucket).then(|| (start, bucket.clone()))
            })
            .collect::<Vec<_>>();
        buckets.sort_by_key(|(start, _)| *start);
        if buckets.len() > TRAFFIC_REPLAY_BUCKETS {
            let drop = buckets.len() - TRAFFIC_REPLAY_BUCKETS;
            if self.last_traffic_bucket > 0 || drop > 0 {
                self.traffic_overflow = true;
            }
            buckets.drain(..drop);
        }
        if self.last_traffic_bucket > 0
            && buckets
                .first()
                .is_some_and(|(start, _)| *start > self.last_traffic_bucket.saturating_add(300))
        {
            self.traffic_overflow = true;
        }
        if let Some((last, _)) = buckets.last() {
            self.last_traffic_bucket = self.last_traffic_bucket.max(*last);
            self.persist();
        }
        let mut snapshot = traffic.clone();
        snapshot.five_minute = buckets.into_iter().map(|(_, bucket)| bucket).collect();
        Some(snapshot)
    }

    pub fn take_new_inbound_ip_samples(
        &mut self,
        samples: &[InboundIpUsageSeriesPoint],
    ) -> Vec<InboundIpUsageSeriesPoint> {
        let mut candidates = samples
            .iter()
            .filter_map(|sample| {
                let minute = parse_rfc3339_unix(&sample.minute)?;
                (minute > self.last_inbound_ip_minute).then(|| (minute, sample.clone()))
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(minute, _)| *minute);
        if candidates.len() > INBOUND_IP_REPLAY_MINUTES {
            let drop = candidates.len() - INBOUND_IP_REPLAY_MINUTES;
            candidates.drain(..drop);
            self.inbound_ip_overflow = true;
        }
        if self.last_inbound_ip_minute > 0
            && candidates
                .first()
                .is_some_and(|(minute, _)| *minute > self.last_inbound_ip_minute.saturating_add(60))
        {
            self.inbound_ip_overflow = true;
        }
        if let Some((last, _)) = candidates.last() {
            self.last_inbound_ip_minute = self.last_inbound_ip_minute.max(*last);
            self.persist();
        }
        candidates.into_iter().map(|(_, sample)| sample).collect()
    }

    pub fn take_overflow_flags(&mut self) -> (bool, bool, bool) {
        (
            std::mem::take(&mut self.resource_overflow),
            std::mem::take(&mut self.traffic_overflow),
            std::mem::take(&mut self.inbound_ip_overflow),
        )
    }

    fn persist(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let payload = PersistedReplayState {
            last_resource_bucket: self.last_resource_bucket,
            resource_rollups: self.resource_rollups.clone(),
            last_traffic_bucket: self.last_traffic_bucket,
            last_inbound_ip_minute: self.last_inbound_ip_minute,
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
        for metric in rollup.values.keys() {
            let (metric_label, mount) = resource_rollup_metric_labels(metric);
            let mut labels = vec![("metric", metric_label.as_str())];
            if let Some(mount) = mount.as_deref() {
                labels.push(("mount", mount));
            }
            sample_with_timestamp(
                out,
                "xp_resource_samples_expected",
                &labels,
                rollup.expected_samples,
                rollup.bucket_start_unix_seconds.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_resource_samples_captured",
        "Captured samples in one closed resource minute bucket.",
    );
    for rollup in rollups {
        for metric in rollup.values.keys() {
            let (metric_label, mount) = resource_rollup_metric_labels(metric);
            let mut labels = vec![("metric", metric_label.as_str())];
            if let Some(mount) = mount.as_deref() {
                labels.push(("mount", mount));
            }
            sample_with_timestamp(
                out,
                "xp_resource_samples_captured",
                &labels,
                rollup.captured_samples,
                rollup.bucket_start_unix_seconds.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_resource_metric_capability",
        "Capability of one resource metric in a closed minute bucket.",
    );
    for rollup in rollups {
        for (metric, value) in &rollup.values {
            let (metric_label, mount) = resource_rollup_metric_labels(metric);
            for capability in [
                Capability::Supported,
                Capability::Partial,
                Capability::Unsupported,
            ] {
                let mut labels = vec![("metric", metric_label.as_str())];
                if let Some(mount) = mount.as_deref() {
                    labels.push(("mount", mount));
                }
                labels.push(("capability", capability.as_str()));
                sample_with_timestamp(
                    out,
                    "xp_resource_metric_capability",
                    &labels,
                    u8::from(capability == value.capability),
                    rollup.bucket_start_unix_seconds.saturating_mul(1_000),
                );
            }
        }
    }
    family(
        out,
        "xp_resource_rollup_capability",
        "Capability of one closed resource minute rollup.",
    );
    for rollup in rollups {
        for capability in [
            Capability::Supported,
            Capability::Partial,
            Capability::Unsupported,
        ] {
            sample_with_timestamp(
                out,
                "xp_resource_rollup_capability",
                &[("capability", capability.as_str())],
                u8::from(capability == rollup.capability),
                rollup.bucket_start_unix_seconds.saturating_mul(1_000),
            );
        }
    }
    let mut rows = Vec::new();
    for rollup in rollups {
        for (metric, value) in &rollup.values {
            let (metric_label, mount) = resource_rollup_metric_labels(metric);
            for (stat, value) in [
                ("min", value.min),
                ("mean", value.mean),
                ("max", value.max),
                ("last", value.last),
            ] {
                if let Some(value) = value {
                    rows.push((
                        rollup.bucket_start_unix_seconds,
                        metric_label.clone(),
                        mount.clone(),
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
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
            .then_with(|| left.3.cmp(right.3))
    });
    family(
        out,
        "xp_resource_minute",
        "Closed resource minute rollup values; stat is min, mean, max or last.",
    );
    for (bucket, metric, mount, stat, value) in rows {
        let mut labels = vec![("metric", metric.as_str())];
        if let Some(mount) = mount.as_deref() {
            labels.push(("mount", mount));
        }
        labels.push(("stat", stat));
        sample_f64_with_timestamp(
            out,
            "xp_resource_minute",
            &labels,
            value,
            bucket.saturating_mul(1_000),
        );
    }
}

/// Publish a one-scrape overflow marker so BFF queries can mark affected windows partial.
pub fn render_replay_overflow(out: &mut String, resource: bool, traffic: bool, inbound_ip: bool) {
    if !(resource || traffic || inbound_ip) {
        return;
    }
    family(
        out,
        "xp_metrics_replay_overflow",
        "Whether one node-local replay buffer dropped its oldest buckets on this scrape.",
    );
    for (stream, overflow) in [
        ("resource", resource),
        ("traffic", traffic),
        ("inbound_ip", inbound_ip),
    ] {
        if overflow {
            sample(out, "xp_metrics_replay_overflow", &[("stream", stream)], 1);
        }
    }
}

/// Render the current runtime component status so Prometheus keeps the state timeline.
pub fn render_runtime_status(out: &mut String, runtime: &LocalNodeRuntimeSnapshot) {
    let summary_observed_at = DateTime::parse_from_rfc3339(&runtime.summary.updated_at)
        .ok()
        .map(|value| value.timestamp().saturating_mul(1_000));
    family(
        out,
        "xp_runtime_component_status",
        "Current status of one managed runtime component; one series per component and status.",
    );
    let mut components = runtime.components.iter().collect::<Vec<_>>();
    components.sort_by_key(|component| component.component.as_str());
    for component in components {
        let observed_at = component_observed_at_ms(component, summary_observed_at);
        let labels = [
            ("component", component.component.as_str()),
            ("status", component.status.as_str()),
        ];
        if let Some(observed_at) = observed_at {
            sample_with_timestamp(out, "xp_runtime_component_status", &labels, 1, observed_at);
        } else {
            sample(out, "xp_runtime_component_status", &labels, 1);
        }
    }
    family(
        out,
        "xp_runtime_summary_status",
        "Current summary status of the node runtime.",
    );
    let labels = [("status", runtime.summary.status.as_str())];
    if let Some(observed_at) = summary_observed_at {
        sample_with_timestamp(out, "xp_runtime_summary_status", &labels, 1, observed_at);
    } else {
        sample(out, "xp_runtime_summary_status", &labels, 1);
    }
    render_runtime_restart_events(out, runtime);
}

fn component_observed_at_ms(
    component: &crate::node_runtime::ComponentRuntimeStatus,
    fallback: Option<i64>,
) -> Option<i64> {
    [
        component.last_ok_at.as_deref(),
        component.last_fail_at.as_deref(),
        component.down_since.as_deref(),
        component.last_restart_at.as_deref(),
        component.last_restart_fail_at.as_deref(),
        component.last_sync_at.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(parse_rfc3339_unix)
    .max()
    .map(|timestamp| timestamp.saturating_mul(1_000))
    .or(fallback)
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

#[derive(Debug, Clone)]
pub struct ServiceMonitorExpectedSlot {
    pub monitor_id: String,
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
    render_service_monitor_metrics_with_capture_gaps(out, points, &[], &[]);
}

/// Render Service Monitor observations plus capture-gap expected slots and truncation markers.
pub fn render_service_monitor_metrics_with_capture_gaps(
    out: &mut String,
    points: &[ServiceMonitorPoint],
    capture_gap_slots: &[ServiceMonitorExpectedSlot],
    capture_gap_truncated: &[String],
) {
    if points.is_empty() && capture_gap_slots.is_empty() && capture_gap_truncated.is_empty() {
        return;
    }
    if !points.is_empty() {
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
    if !points.is_empty() || !capture_gap_slots.is_empty() {
        let mut expected_slots = std::collections::BTreeMap::new();
        for slot in capture_gap_slots {
            expected_slots.insert(
                (slot.monitor_id.clone(), slot.slot_unix_seconds),
                slot.expected_observers,
            );
        }
        for point in points {
            expected_slots.insert(
                (point.monitor_id.clone(), point.slot_unix_seconds),
                point.expected_observers,
            );
        }
        family(
            out,
            "xp_service_monitor_expected_slot",
            "Expected observers for one scheduled Service Monitor slot, stamped at the slot start.",
        );
        for ((monitor_id, slot_unix_seconds), expected_observers) in expected_slots {
            sample_with_timestamp(
                out,
                "xp_service_monitor_expected_slot",
                &[("monitor_id", monitor_id.as_str())],
                expected_observers,
                slot_unix_seconds.saturating_mul(1_000),
            );
        }
    }
    if !capture_gap_truncated.is_empty() {
        family(
            out,
            "xp_service_monitor_capture_gap_truncated",
            "Whether capture-gap expected slots were truncated for this monitor.",
        );
        for monitor_id in capture_gap_truncated {
            sample(
                out,
                "xp_service_monitor_capture_gap_truncated",
                &[("monitor_id", monitor_id.as_str())],
                1,
            );
        }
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
        let source = match sampling.source {
            crate::traffic_source::TrafficSource::Xray => "xray",
            crate::traffic_source::TrafficSource::XpProxy => "xp_proxy",
        };
        sample_f64(
            out,
            "xp_traffic_source_state",
            &[("state", state), ("source", source)],
            1.0,
        );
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
        sample(
            out,
            "xp_traffic_last_sample_timestamp_seconds",
            &[],
            last_sample_at,
        );
        if let Some(cycle) = &traffic.cycle {
            family(
                out,
                "xp_traffic_cycle_uplink_bytes_total",
                "Current traffic cycle uplink bytes.",
            );
            sample(
                out,
                "xp_traffic_cycle_uplink_bytes_total",
                &[("mode", cycle.mode.as_str())],
                cycle.uplink_bytes,
            );
            family(
                out,
                "xp_traffic_cycle_downlink_bytes_total",
                "Current traffic cycle downlink bytes.",
            );
            sample(
                out,
                "xp_traffic_cycle_downlink_bytes_total",
                &[("mode", cycle.mode.as_str())],
                cycle.downlink_bytes,
            );
            family(
                out,
                "xp_traffic_cycle_complete",
                "Whether the current traffic cycle has complete coverage.",
            );
            sample(
                out,
                "xp_traffic_cycle_complete",
                &[("mode", cycle.mode.as_str())],
                u8::from(cycle.complete),
            );
            for (name, help, value) in [
                (
                    "xp_traffic_cycle_start_timestamp_seconds",
                    "Unix time when the current traffic cycle started.",
                    parse_rfc3339_unix(&cycle.start_at),
                ),
                (
                    "xp_traffic_cycle_end_timestamp_seconds",
                    "Unix time when the current traffic cycle ends.",
                    parse_rfc3339_unix(&cycle.end_at),
                ),
                (
                    "xp_traffic_cycle_tracking_since_timestamp_seconds",
                    "Unix time when traffic tracking started for the current cycle.",
                    parse_rfc3339_unix(&cycle.tracking_since),
                ),
            ] {
                if let Some(value) = value {
                    family(out, name, help);
                    sample(out, name, &[("mode", cycle.mode.as_str())], value);
                }
            }
        }
    }
    let mut buckets = traffic
        .five_minute
        .iter()
        .filter_map(|bucket| {
            let start = parse_rfc3339_unix(&bucket.start_at)?;
            let end = parse_rfc3339_unix(&bucket.end_at).unwrap_or(start.saturating_add(300));
            Some((start, end, bucket))
        })
        .collect::<Vec<_>>();
    buckets.sort_by_key(|(start, _, _)| *start);
    if buckets.is_empty() {
        return;
    }
    family(
        out,
        "xp_traffic_uplink_bytes_delta",
        "Uplink bytes observed in one 5-minute traffic bucket.",
    );
    for (_, end, bucket) in &buckets {
        if let Some(value) = bucket.uplink_bytes {
            sample_with_timestamp(
                out,
                "xp_traffic_uplink_bytes_delta",
                &[("resolution", "5m")],
                value,
                end.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_traffic_downlink_bytes_delta",
        "Downlink bytes observed in one 5-minute traffic bucket.",
    );
    for (_, end, bucket) in &buckets {
        if let Some(value) = bucket.downlink_bytes {
            sample_with_timestamp(
                out,
                "xp_traffic_downlink_bytes_delta",
                &[("resolution", "5m")],
                value,
                end.saturating_mul(1_000),
            );
        }
    }
    family(
        out,
        "xp_traffic_bucket_complete",
        "Whether one 5-minute traffic bucket has complete coverage.",
    );
    for (_, end, bucket) in &buckets {
        sample_with_timestamp(
            out,
            "xp_traffic_bucket_complete",
            &[("resolution", "5m")],
            u8::from(bucket.complete),
            end.saturating_mul(1_000),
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
        "xp_tcp_connections",
        "Total TCP connections observed in the latest sampled minute.",
    );
    sample_with_timestamp(out, "xp_tcp_connections", &[], minute.total, timestamp_ms);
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
        let mut sorted = samples
            .iter()
            .filter_map(|sample| parse_rfc3339_unix(&sample.minute).map(|ts| (ts, sample)))
            .collect::<Vec<_>>();
        sorted.sort_by_key(|(ts, _)| *ts);
        family(
            out,
            "xp_inbound_unique_ips",
            "Unique inbound client IPs observed in one minute.",
        );
        for (timestamp, sample) in sorted {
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
