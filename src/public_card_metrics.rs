//! Prometheus metrics backing the public XP status card.
//!
//! Each scrape target publishes only its own local 24-hour history. The blog
//! relay combines those per-node hour series through Prometheus, so this
//! exporter stays bounded and never exposes node ids, addresses, or user data.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration as ChronoDuration, Timelike as _, Utc};

#[cfg(test)]
use chrono::SecondsFormat;

use crate::{
    metrics_publication::{family, sample},
    node_history::TrafficReport,
    node_runtime::{
        LocalNodeRuntimeSnapshot, NodeRuntimeHistorySlot, RUNTIME_ROLE_XP_PROXY, RuntimeStatus,
        RuntimeSummaryStatus,
    },
};

pub const HOURS: usize = 24;
pub const STATUS_CARD_BODY_BOUND_BYTES: usize = 32_768;
const NODE_NAME_LABEL_MAX_BYTES: usize = 64;
pub const FIVE_MINUTE_STEP_SECONDS: i64 = 5 * 60;
const FIVE_MINUTE_BUCKETS_PER_HOUR: usize = 12;
const COMPONENT_ORDER: [&str; 5] = ["xp", "xray", RUNTIME_ROLE_XP_PROXY, "cloudflared", "ddns"];

#[derive(Clone, Copy)]
struct TrafficPoint {
    total_bytes: Option<u64>,
    complete: bool,
}

#[derive(Clone, Copy)]
struct SlotSnapshot {
    status: RuntimeSummaryStatus,
    components: [Option<RuntimeStatus>; 5],
}

#[derive(Clone, Copy)]
pub struct HourTraffic {
    pub total_bytes: Option<u64>,
    pub complete: bool,
}

fn floor_five_minutes(now: DateTime<Utc>) -> DateTime<Utc> {
    let minutes = now.minute() as i64;
    let seconds = now.second() as i64;
    let since = (minutes % 5) * 60 + seconds;
    (now - ChronoDuration::seconds(since))
        .with_nanosecond(0)
        .unwrap_or(now)
}

fn bounded_node_name(value: &str) -> String {
    let mut name = String::new();
    for character in value.trim().chars() {
        if name.len() + character.len_utf8() > NODE_NAME_LABEL_MAX_BYTES {
            break;
        }
        name.push(character);
    }
    if name.is_empty() {
        "node".to_string()
    } else {
        name
    }
}

fn hour_starts(now: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    let window_end = floor_five_minutes(now);
    (0..HOURS as i64)
        .map(|index| window_end - ChronoDuration::hours(HOURS as i64 - index))
        .collect()
}

#[cfg(test)]
fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn slots_by_instant(slots: &[NodeRuntimeHistorySlot]) -> BTreeMap<i64, SlotSnapshot> {
    slots
        .iter()
        .filter_map(|slot| {
            let at = DateTime::parse_from_rfc3339(&slot.slot_start).ok()?;
            let mut components = [None; 5];
            for component in &slot.components {
                if let Some(index) = COMPONENT_ORDER
                    .iter()
                    .position(|name| *name == component.component)
                {
                    components[index] = Some(component.status);
                }
            }
            Some((
                at.timestamp(),
                SlotSnapshot {
                    status: slot.status,
                    components,
                },
            ))
        })
        .collect()
}

fn hour_slot_starts(hour_start: DateTime<Utc>) -> [DateTime<Utc>; 2] {
    let minutes = hour_start.minute();
    let minutes_to_next_slot = (30 - (minutes % 30)) % 30;
    let first = hour_start + ChronoDuration::minutes(minutes_to_next_slot as i64);
    [first, first + ChronoDuration::minutes(30)]
}

fn aggregate_statuses(statuses: &[RuntimeSummaryStatus]) -> RuntimeSummaryStatus {
    let known_count = statuses
        .iter()
        .filter(|status| !matches!(status, RuntimeSummaryStatus::Unknown))
        .count();
    if known_count == 0 {
        return RuntimeSummaryStatus::Unknown;
    }
    if known_count == statuses.len()
        && statuses
            .iter()
            .all(|status| matches!(status, RuntimeSummaryStatus::Up))
    {
        return RuntimeSummaryStatus::Up;
    }
    if known_count == statuses.len()
        && statuses
            .iter()
            .all(|status| matches!(status, RuntimeSummaryStatus::Down))
    {
        return RuntimeSummaryStatus::Down;
    }
    RuntimeSummaryStatus::Degraded
}

fn status_code(status: RuntimeSummaryStatus) -> u8 {
    match status {
        RuntimeSummaryStatus::Unknown => 0,
        RuntimeSummaryStatus::Up => 1,
        RuntimeSummaryStatus::Degraded => 2,
        RuntimeSummaryStatus::Down => 3,
    }
}

fn component_status_code(status: RuntimeStatus) -> u8 {
    match status {
        RuntimeStatus::Unknown | RuntimeStatus::Disabled => 0,
        RuntimeStatus::Up => 1,
        RuntimeStatus::Degraded => 2,
        RuntimeStatus::Down => 3,
    }
}

fn aggregate_hour_status(
    slots: &BTreeMap<i64, SlotSnapshot>,
    hour_start: DateTime<Utc>,
) -> RuntimeSummaryStatus {
    let statuses = hour_slot_starts(hour_start).map(|at| {
        slots
            .get(&at.timestamp())
            .map(|slot| slot.status)
            .unwrap_or(RuntimeSummaryStatus::Unknown)
    });
    aggregate_statuses(&statuses)
}

fn aggregate_component_statuses(first: RuntimeStatus, second: RuntimeStatus) -> RuntimeStatus {
    let statuses = [first, second];
    let known_count = statuses
        .iter()
        .filter(|status| !matches!(status, RuntimeStatus::Unknown | RuntimeStatus::Disabled))
        .count();
    if known_count == 0 {
        return RuntimeStatus::Unknown;
    }
    if known_count == statuses.len() && statuses.iter().all(|status| *status == RuntimeStatus::Up) {
        return RuntimeStatus::Up;
    }
    if known_count == statuses.len() && statuses.iter().all(|status| *status == RuntimeStatus::Down)
    {
        return RuntimeStatus::Down;
    }
    RuntimeStatus::Degraded
}

fn aggregate_hour_components(
    slots: &BTreeMap<i64, SlotSnapshot>,
    hour_start: DateTime<Utc>,
) -> Vec<(&'static str, RuntimeStatus)> {
    let starts = hour_slot_starts(hour_start);
    let first = slots.get(&starts[0].timestamp());
    let second = slots.get(&starts[1].timestamp());
    let mut components = Vec::new();
    for (index, name) in COMPONENT_ORDER.iter().enumerate() {
        let first_status = first.and_then(|slot| slot.components[index]);
        let second_status = second.and_then(|slot| slot.components[index]);
        if first_status.is_none() && second_status.is_none() {
            continue;
        }
        components.push((
            *name,
            aggregate_component_statuses(
                first_status.unwrap_or(RuntimeStatus::Unknown),
                second_status.unwrap_or(RuntimeStatus::Unknown),
            ),
        ));
    }
    components
}

fn traffic_points_by_instant(report: &TrafficReport) -> BTreeMap<i64, TrafficPoint> {
    report
        .current
        .iter()
        .filter_map(|point| {
            let start = DateTime::parse_from_rfc3339(&point.start_at).ok()?;
            let total_bytes = match (point.uplink_bytes, point.downlink_bytes) {
                (Some(uplink), Some(downlink)) => Some(uplink.saturating_add(downlink)),
                _ => None,
            };
            Some((
                start.timestamp(),
                TrafficPoint {
                    total_bytes,
                    complete: point.complete,
                },
            ))
        })
        .collect()
}

fn aggregate_traffic_hours(
    report: Option<&TrafficReport>,
    hour_starts: &[DateTime<Utc>],
) -> Vec<HourTraffic> {
    let points = report.map(traffic_points_by_instant).unwrap_or_default();
    hour_starts
        .iter()
        .map(|start| {
            let mut total_bytes: Option<u64> = None;
            let mut complete = true;
            for bucket in 0..FIVE_MINUTE_BUCKETS_PER_HOUR {
                let step_start = *start + ChronoDuration::minutes((bucket * 5) as i64);
                match points.get(&step_start.timestamp()) {
                    Some(point) if point.total_bytes.is_some() => {
                        total_bytes = Some(
                            total_bytes
                                .unwrap_or(0)
                                .saturating_add(point.total_bytes.unwrap_or(0)),
                        );
                        complete &= point.complete;
                    }
                    _ => complete = false,
                }
            }
            HourTraffic {
                total_bytes,
                complete: complete && total_bytes.is_some(),
            }
        })
        .collect()
}

/// Render one node's 24-hour status history as Prometheus gauges.
///
/// `hour_offset` runs from `0` (the oldest hour) to `23` (the most recent
/// completed hour). `xp_public_window_end_seconds` anchors those offsets so a
/// relay can align nodes that scraped a few seconds apart.
pub fn render(
    runtime: &LocalNodeRuntimeSnapshot,
    node_name: &str,
    node_rank: u64,
    traffic: Option<&TrafficReport>,
    now: DateTime<Utc>,
) -> String {
    let node_name = bounded_node_name(node_name);
    let hour_starts = hour_starts(now);
    let slots = slots_by_instant(&runtime.recent_slots);
    let traffic_hours = aggregate_traffic_hours(traffic, &hour_starts);
    let mut out = String::with_capacity(4096);

    family(
        &mut out,
        "xp_public_window_end_seconds",
        "Unix time of the shared five-minute-aligned 24-hour card window.",
    );
    sample(
        &mut out,
        "xp_public_window_end_seconds",
        &[],
        floor_five_minutes(now).timestamp(),
    );

    family(
        &mut out,
        "xp_public_node_order",
        "Configured display order of one node, starting at 1.",
    );
    sample(
        &mut out,
        "xp_public_node_order",
        &[("node_name", &node_name)],
        node_rank,
    );

    family(
        &mut out,
        "xp_public_node_uptime_hour",
        "Node runtime summary state code for one hour offset: 0 unknown, 1 up, 2 degraded, 3 down.",
    );
    for (offset, start) in hour_starts.iter().enumerate() {
        let state = aggregate_hour_status(&slots, *start);
        sample(
            &mut out,
            "xp_public_node_uptime_hour",
            &[
                ("hour_offset", &offset.to_string()),
                ("node_name", &node_name),
            ],
            status_code(state),
        );
    }

    family(
        &mut out,
        "xp_public_node_component_hour",
        "Enabled component state code for one hour offset: 0 unknown, 1 up, 2 degraded, 3 down.",
    );
    for (offset, start) in hour_starts.iter().enumerate() {
        for (component, status) in aggregate_hour_components(&slots, *start) {
            sample(
                &mut out,
                "xp_public_node_component_hour",
                &[
                    ("component", component),
                    ("hour_offset", &offset.to_string()),
                    ("node_name", &node_name),
                ],
                component_status_code(status),
            );
        }
    }

    family(
        &mut out,
        "xp_public_traffic_hour_bytes",
        "Known uplink plus downlink bytes for one node and hour offset.",
    );
    for (offset, hour) in traffic_hours.iter().enumerate() {
        if let Some(total_bytes) = hour.total_bytes {
            sample(
                &mut out,
                "xp_public_traffic_hour_bytes",
                &[
                    ("hour_offset", &offset.to_string()),
                    ("node_name", &node_name),
                ],
                total_bytes,
            );
        }
    }

    family(
        &mut out,
        "xp_public_traffic_hour_complete",
        "Whether one node's traffic hour offset is complete, 1 or 0.",
    );
    for (offset, hour) in traffic_hours.iter().enumerate() {
        sample(
            &mut out,
            "xp_public_traffic_hour_complete",
            &[
                ("hour_offset", &offset.to_string()),
                ("node_name", &node_name),
            ],
            u8::from(hour.complete),
        );
    }

    out
}

#[cfg(test)]
pub(crate) fn traffic_report_fixture(
    start: DateTime<Utc>,
    per_point: u64,
    complete: bool,
) -> TrafficReport {
    use crate::node_history::{TrafficSeriesPoint, TrafficSummary};

    let current = (0..288)
        .map(|index| {
            let at = start + ChronoDuration::minutes(index * 5);
            TrafficSeriesPoint {
                start_at: at.to_rfc3339_opts(SecondsFormat::Secs, true),
                end_at: (at + ChronoDuration::minutes(5))
                    .to_rfc3339_opts(SecondsFormat::Secs, true),
                uplink_bytes: Some(per_point),
                downlink_bytes: Some(per_point),
                total_bytes: Some(per_point * 2),
                complete,
                is_current_day: false,
            }
        })
        .collect();
    TrafficReport {
        window: "24h".to_string(),
        window_start_at: start.to_rfc3339_opts(SecondsFormat::Secs, true),
        window_end_at: (start + ChronoDuration::hours(24))
            .to_rfc3339_opts(SecondsFormat::Secs, true),
        timezone: "UTC".to_string(),
        summary: TrafficSummary {
            mode: "monthly".to_string(),
            cycle_start_at: None,
            cycle_end_at: None,
            uplink_bytes: 0,
            downlink_bytes: 0,
            total_bytes: 0,
            complete: true,
            tracking_since: None,
        },
        current,
        reference: None,
        partial: !complete,
        sampling: None,
        last_sample_at: Some(
            (start + ChronoDuration::hours(24)).to_rfc3339_opts(SecondsFormat::Secs, true),
        ),
        warnings: Vec::new(),
    }
}

#[cfg(test)]
#[path = "public_card_metrics_tests.rs"]
mod tests;
