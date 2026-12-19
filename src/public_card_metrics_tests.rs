use chrono::{DateTime, Duration as ChronoDuration, Utc};

use super::*;
use crate::node_runtime::{
    LocalNodeRuntimeSnapshot, NodeRuntimeHistorySlot, NodeRuntimeSlotComponentStatus,
    NodeRuntimeSummary, RuntimeStatus, RuntimeSummaryStatus,
};
use crate::public_card_metrics::traffic_report_fixture;

fn date(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("timestamp")
        .with_timezone(&Utc)
}

fn hour_start(now: &str) -> DateTime<Utc> {
    floor_five_minutes(date(now)) - ChronoDuration::hours(1)
}

fn slot(
    start: DateTime<Utc>,
    status: RuntimeSummaryStatus,
    components: &[(&str, RuntimeStatus)],
) -> NodeRuntimeHistorySlot {
    NodeRuntimeHistorySlot {
        slot_start: rfc3339(start),
        status,
        components: components
            .iter()
            .map(|(name, status)| NodeRuntimeSlotComponentStatus {
                component: (*name).to_string(),
                status: *status,
            })
            .collect(),
    }
}

fn runtime(slots: Vec<NodeRuntimeHistorySlot>) -> LocalNodeRuntimeSnapshot {
    LocalNodeRuntimeSnapshot {
        node_id: xp_test_fixtures::label_node1().to_string(),
        summary: NodeRuntimeSummary {
            status: RuntimeSummaryStatus::Up,
            updated_at: xp_test_fixtures::baseline_timestamp().to_owned(),
        },
        components: Vec::new(),
        ingress_runtime: None,
        recent_slots: slots,
        events: Vec::new(),
    }
}

#[test]
fn maps_two_half_hour_slots_into_one_hour_bucket() {
    let start = hour_start("2026-12-18T12:34:00Z");
    let slots = BTreeMap::from([
        (
            start.timestamp(),
            SlotSnapshot {
                status: RuntimeSummaryStatus::Up,
                components: [None; 5],
            },
        ),
        (
            (start + ChronoDuration::minutes(30)).timestamp(),
            SlotSnapshot {
                status: RuntimeSummaryStatus::Up,
                components: [None; 5],
            },
        ),
    ]);
    assert_eq!(
        aggregate_hour_status(&slots, start),
        RuntimeSummaryStatus::Up
    );

    let missing_second = BTreeMap::from([(
        start.timestamp(),
        SlotSnapshot {
            status: RuntimeSummaryStatus::Up,
            components: [None; 5],
        },
    )]);
    assert_eq!(
        aggregate_hour_status(&missing_second, start),
        RuntimeSummaryStatus::Degraded
    );
}

#[test]
fn picks_nearest_half_hour_slots_for_rolling_hour_buckets() {
    let cases = [
        (
            "2026-12-18T11:00:00Z",
            "2026-12-18T11:00:00Z",
            "2026-12-18T11:30:00Z",
        ),
        (
            "2026-12-18T11:05:00Z",
            "2026-12-18T11:00:00Z",
            "2026-12-18T11:30:00Z",
        ),
        (
            "2026-12-18T11:15:00Z",
            "2026-12-18T11:00:00Z",
            "2026-12-18T11:30:00Z",
        ),
        (
            "2026-12-18T11:20:00Z",
            "2026-12-18T11:30:00Z",
            "2026-12-18T12:00:00Z",
        ),
        (
            "2026-12-18T11:30:00Z",
            "2026-12-18T11:30:00Z",
            "2026-12-18T12:00:00Z",
        ),
        (
            "2026-12-18T11:35:00Z",
            "2026-12-18T11:30:00Z",
            "2026-12-18T12:00:00Z",
        ),
        (
            "2026-12-18T11:45:00Z",
            "2026-12-18T11:30:00Z",
            "2026-12-18T12:00:00Z",
        ),
        (
            "2026-12-18T11:50:00Z",
            "2026-12-18T12:00:00Z",
            "2026-12-18T12:30:00Z",
        ),
    ];
    for (hour, expected_first, expected_second) in cases {
        assert_eq!(
            hour_slot_starts(date(hour)),
            [date(expected_first), date(expected_second)],
            "hour {hour}"
        );
    }
}

#[test]
fn render_unaligned_window_uses_nearest_status_slots() {
    let now = date("2026-12-18T12:36:00Z");
    let slots = vec![
        slot(
            date("2026-12-18T11:30:00Z"),
            RuntimeSummaryStatus::Up,
            &[("xp", RuntimeStatus::Up)],
        ),
        slot(
            date("2026-12-18T12:00:00Z"),
            RuntimeSummaryStatus::Up,
            &[("xp", RuntimeStatus::Up)],
        ),
        slot(
            date("2026-12-18T12:30:00Z"),
            RuntimeSummaryStatus::Down,
            &[("xp", RuntimeStatus::Down)],
        ),
    ];
    let body = render(&runtime(slots), 1, None, now);
    assert_eq!(floor_five_minutes(now), date("2026-12-18T12:35:00Z"));
    assert!(body.contains("xp_public_node_uptime_hour{hour_offset=\"23\"} 1\n"));
    assert!(
        body.contains("xp_public_node_component_hour{component=\"xp\",hour_offset=\"23\"} 1\n")
    );
}

#[test]
fn aggregates_component_statuses_without_hiding_missing_slots() {
    let start = hour_start("2026-12-18T12:34:00Z");
    let slots = BTreeMap::from([
        (
            start.timestamp(),
            SlotSnapshot {
                status: RuntimeSummaryStatus::Degraded,
                components: [
                    Some(RuntimeStatus::Up),
                    None,
                    Some(RuntimeStatus::Up),
                    Some(RuntimeStatus::Up),
                    None,
                ],
            },
        ),
        (
            (start + ChronoDuration::minutes(30)).timestamp(),
            SlotSnapshot {
                status: RuntimeSummaryStatus::Degraded,
                components: [
                    Some(RuntimeStatus::Up),
                    None,
                    Some(RuntimeStatus::Down),
                    Some(RuntimeStatus::Unknown),
                    None,
                ],
            },
        ),
    ]);
    assert_eq!(
        aggregate_hour_components(&slots, start),
        vec![
            ("xp", RuntimeStatus::Up),
            ("xp_proxy", RuntimeStatus::Degraded),
            ("cloudflared", RuntimeStatus::Degraded),
        ]
    );
}

#[test]
fn sums_traffic_and_preserves_gaps() {
    let start = hour_start("2026-12-18T12:34:00Z");
    let report = traffic_report_fixture(start - ChronoDuration::hours(23), 50, true);
    let hours = aggregate_traffic_hours(Some(&report), &[start]);
    assert_eq!(hours[0].total_bytes, Some(50 * 2 * 12));
    assert!(hours[0].complete);

    let mut partial = report.clone();
    let target = start.timestamp();
    if let Some(point) = partial.current.iter_mut().find(|point| {
        DateTime::parse_from_rfc3339(&point.start_at)
            .map(|at| at.timestamp() == target)
            .unwrap_or(false)
    }) {
        point.complete = false;
    }
    let hours = aggregate_traffic_hours(Some(&partial), &[start]);
    assert_eq!(hours[0].total_bytes, Some(50 * 2 * 12));
    assert!(!hours[0].complete);

    let mut missing = report;
    missing.current.retain(|point| {
        DateTime::parse_from_rfc3339(&point.start_at)
            .map(|at| at.timestamp() != target)
            .unwrap_or(true)
    });
    let hours = aggregate_traffic_hours(Some(&missing), &[start]);
    assert_eq!(hours[0].total_bytes, Some(50 * 2 * 11));
    assert!(!hours[0].complete);

    let no_report = aggregate_traffic_hours(None, &[start]);
    assert_eq!(no_report[0].total_bytes, None);
    assert!(!no_report[0].complete);
}

#[test]
fn renders_bounded_hour_series_with_offsets_and_node_name() {
    let now = date("2026-12-18T12:34:00Z");
    let start = hour_start("2026-12-18T12:34:00Z");
    let mut slots = Vec::new();
    for offset in 0..24 {
        let hour = start - ChronoDuration::hours(23 - offset);
        let slot_start = hour_slot_starts(hour)[0];
        slots.push(slot(
            slot_start,
            RuntimeSummaryStatus::Up,
            &[
                ("xp", RuntimeStatus::Up),
                (
                    "xp_proxy",
                    if offset == 23 {
                        RuntimeStatus::Down
                    } else {
                        RuntimeStatus::Up
                    },
                ),
                ("cloudflared", RuntimeStatus::Up),
            ],
        ));
        slots.push(slot(
            slot_start + ChronoDuration::minutes(30),
            RuntimeSummaryStatus::Up,
            &[
                ("xp", RuntimeStatus::Up),
                (
                    "xp_proxy",
                    if offset == 23 {
                        RuntimeStatus::Down
                    } else {
                        RuntimeStatus::Up
                    },
                ),
                ("cloudflared", RuntimeStatus::Up),
            ],
        ));
    }
    let report = traffic_report_fixture(start - ChronoDuration::hours(23), 10, true);
    let body = render(&runtime(slots), 1, Some(&report), now);

    assert!(body.contains("# TYPE xp_public_window_end_seconds gauge"));
    assert!(body.contains(&format!(
        "xp_public_window_end_seconds {}\n",
        floor_five_minutes(now).timestamp()
    )));
    assert_eq!(body.matches("xp_public_node_uptime_hour{").count(), HOURS);
    assert!(body.contains("xp_public_node_uptime_hour{hour_offset=\"23\"} 1\n"));
    assert!(body.contains(concat!(
        "xp_public_node_component_hour{component=\"xp_proxy\",",
        "hour_offset=\"23\"} 3\n"
    )));
    assert_eq!(
        body.matches("xp_public_node_component_hour{").count(),
        HOURS * 3
    );
    assert!(body.contains("xp_public_traffic_hour_bytes{hour_offset=\"23\"} 240\n"));
    assert!(body.contains("xp_public_traffic_hour_complete{hour_offset=\"23\"} 1\n"));
}

#[test]
fn omits_component_rows_for_slots_without_component_history() {
    let now = date("2026-12-18T12:34:00Z");
    let start = hour_start("2026-12-18T12:34:00Z");
    let slots = vec![
        slot(start, RuntimeSummaryStatus::Unknown, &[]),
        slot(
            start + ChronoDuration::minutes(30),
            RuntimeSummaryStatus::Unknown,
            &[],
        ),
    ];
    let body = render(&runtime(slots), 1, None, now);
    assert!(!body.contains("xp_public_node_component_hour{"));
    assert!(body.contains("xp_public_node_uptime_hour{hour_offset=\"0\"} 0\n"));
    assert!(!body.contains("xp_public_traffic_hour_bytes{"));
    assert_eq!(
        body.matches("xp_public_traffic_hour_complete{").count(),
        HOURS
    );
    assert!(body.contains("xp_public_traffic_hour_complete{hour_offset=\"0\"} 0\n"));
}
