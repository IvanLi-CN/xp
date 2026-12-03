use crate::traffic_source::{SamplingState, TrafficSampling, TrafficSource};
use crate::{
    node_history::{
        NodeHistoryHandle, NodeTrafficSample, TrafficCycleContext, TrafficCycleMode, TrafficSample,
        TrafficWindow,
    },
    node_runtime::{LocalNodeRuntimeSnapshot, NodeRuntimeSummary, RuntimeSummaryStatus},
};
use std::collections::{BTreeMap, BTreeSet};

fn runtime() -> LocalNodeRuntimeSnapshot {
    LocalNodeRuntimeSnapshot {
        node_id: xp_test_fixtures::label_node_a().to_owned(),
        summary: NodeRuntimeSummary {
            status: RuntimeSummaryStatus::Up,
            updated_at: xp_test_fixtures::timestamp_at20260520_t000000_z().to_owned(),
        },
        components: Vec::new(),
        ingress_runtime: None,
        recent_slots: Vec::new(),
        events: Vec::new(),
    }
}

fn sampling(state: SamplingState, source: TrafficSource) -> TrafficSampling {
    TrafficSampling {
        state,
        source,
        detail: None,
    }
}

fn totals(membership_key: &str, up: u64, down: u64) -> crate::node_history::NodeTrafficTotals {
    crate::node_history::NodeTrafficTotals {
        membership_key: membership_key.to_string(),
        user_id: None,
        is_probe: false,
        uplink_total: up,
        downlink_total: down,
        scope_excluded: false,
    }
}

#[tokio::test]
async fn unsupported_sampling_records_state_without_writing_zero_buckets() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let now = "2026-05-20T00:05:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();

    handle
        .record_traffic_sample_with_status(
            now,
            xp_test_fixtures::label_node_a(),
            TrafficSample::degraded(sampling(SamplingState::Unsupported, TrafficSource::XpProxy)),
            runtime(),
        )
        .await;

    let snapshot = handle
        .snapshot(xp_test_fixtures::label_node_a())
        .await
        .unwrap();
    assert_eq!(snapshot.sampling.unwrap().state, SamplingState::Unsupported);
    let rollup = snapshot.traffic.unwrap();
    assert!(rollup.five_minute.is_empty());
    assert!(rollup.last_sample_at.is_none());
}

#[tokio::test]
async fn degraded_sampling_keeps_previous_real_buckets() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));

    for (at, up, down) in [
        ("2026-05-20T00:00:00Z", 100u64, 300u64),
        ("2026-05-20T00:05:00Z", 160, 380),
    ] {
        handle
            .record_local_sample(
                at.parse().unwrap(),
                xp_test_fixtures::label_node_a(),
                Some(vec![totals("membership-a", up, down)]),
                runtime(),
            )
            .await;
    }
    handle
        .record_traffic_sample_with_status(
            "2026-05-20T00:10:00Z".parse().unwrap(),
            xp_test_fixtures::label_node_a(),
            TrafficSample::degraded(sampling(SamplingState::Unavailable, TrafficSource::Xray)),
            runtime(),
        )
        .await;

    let rollup = handle
        .snapshot(xp_test_fixtures::label_node_a())
        .await
        .unwrap()
        .traffic
        .unwrap();
    assert_eq!(rollup.five_minute.len(), 2);
    assert_eq!(rollup.five_minute[1].uplink_bytes, Some(60));
    assert_eq!(
        rollup.last_sample_at.as_deref(),
        Some("2026-05-20T00:05:00Z")
    );
}

#[tokio::test]
async fn report_is_partial_and_null_when_sampling_is_unsupported() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let now = "2026-05-20T00:05:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();

    handle
        .record_traffic_sample_with_status(
            now,
            xp_test_fixtures::label_node_a(),
            TrafficSample::degraded(sampling(SamplingState::Unsupported, TrafficSource::XpProxy)),
            runtime(),
        )
        .await;

    let report = handle
        .node_traffic_report(
            xp_test_fixtures::label_node_a(),
            TrafficWindow::Hours24,
            now,
        )
        .await
        .unwrap();
    assert!(report.partial);
    assert!(!report.summary.complete);
    assert_eq!(
        report.sampling.as_ref().map(|s| s.state),
        Some(SamplingState::Unsupported)
    );
    assert!(
        report
            .current
            .iter()
            .all(|point| point.total_bytes.is_none())
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("sampling unsupported"))
    );
}

#[tokio::test]
async fn switching_traffic_source_resets_baseline_once() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));

    let sample = |source, up: u64, down: u64| {
        TrafficSample::collected(
            sampling(SamplingState::Active, source),
            NodeTrafficSample {
                totals: vec![totals("membership-a", up, down)],
                unavailable_users: BTreeSet::new(),
                complete: true,
                warnings: Vec::new(),
                cycle: None,
                user_cycles: BTreeMap::new(),
            },
        )
    };
    handle
        .record_traffic_sample_with_status(
            "2026-05-20T00:00:00Z".parse().unwrap(),
            xp_test_fixtures::label_node_a(),
            sample(TrafficSource::Xray, 100, 300),
            runtime(),
        )
        .await;
    handle
        .record_traffic_sample_with_status(
            "2026-05-20T00:05:00Z".parse().unwrap(),
            xp_test_fixtures::label_node_a(),
            // Counters restart from zero on the new data plane.
            sample(TrafficSource::XpProxy, 0, 0),
            runtime(),
        )
        .await;

    let bucket = handle
        .snapshot(xp_test_fixtures::label_node_a())
        .await
        .unwrap()
        .traffic
        .unwrap()
        .five_minute
        .pop()
        .unwrap();
    assert!(bucket.uplink_bytes.is_none());
    assert!(!bucket.complete);
    assert!(
        bucket
            .warnings
            .iter()
            .any(|w| w.contains("traffic source changed"))
    );
    assert!(!bucket.warnings.iter().any(|w| w.contains("counter reset")));
}

fn user_totals(
    membership_key: &str,
    user_id: &str,
    up: u64,
    down: u64,
) -> crate::node_history::NodeTrafficTotals {
    crate::node_history::NodeTrafficTotals {
        membership_key: membership_key.to_string(),
        user_id: Some(user_id.to_string()),
        is_probe: false,
        uplink_total: up,
        downlink_total: down,
        scope_excluded: false,
    }
}

fn excluded_totals(membership_key: &str, user_id: &str) -> crate::node_history::NodeTrafficTotals {
    crate::node_history::NodeTrafficTotals {
        membership_key: membership_key.to_string(),
        user_id: Some(user_id.to_string()),
        is_probe: false,
        uplink_total: 0,
        downlink_total: 0,
        scope_excluded: true,
    }
}

fn collected_sample(
    totals: Vec<crate::node_history::NodeTrafficTotals>,
    warnings: Vec<String>,
) -> TrafficSample {
    let complete = warnings.is_empty();
    TrafficSample::collected(
        sampling(SamplingState::Active, TrafficSource::XpProxy),
        NodeTrafficSample {
            totals,
            unavailable_users: BTreeSet::new(),
            complete,
            warnings,
            cycle: None,
            user_cycles: BTreeMap::new(),
        },
    )
}

fn collected_sample_with_cycles(
    totals: Vec<crate::node_history::NodeTrafficTotals>,
    warnings: Vec<String>,
    cycle: TrafficCycleContext,
    user_cycles: BTreeMap<String, TrafficCycleContext>,
) -> TrafficSample {
    let complete = warnings.is_empty();
    TrafficSample::collected(
        sampling(SamplingState::Active, TrafficSource::XpProxy),
        NodeTrafficSample {
            totals,
            unavailable_users: BTreeSet::new(),
            complete,
            warnings,
            cycle: Some(cycle),
            user_cycles,
        },
    )
}

#[tokio::test]
async fn uncounted_membership_yields_a_lower_bound_and_partial_report() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let node = xp_test_fixtures::label_node_a();
    let counted_user = xp_test_fixtures::primary_user_id();
    let uncounted_user = xp_test_fixtures::secondary_user_id();
    let scope_warning =
        "endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted"
            .to_string();
    let sample = |up: u64, down: u64| {
        collected_sample(
            vec![
                user_totals("membership-a", counted_user, up, down),
                excluded_totals("membership-b", uncounted_user),
            ],
            vec![scope_warning.clone()],
        )
    };

    handle
        .record_traffic_sample_with_status(
            "2026-05-20T00:00:00Z".parse().unwrap(),
            node,
            sample(100, 200),
            runtime(),
        )
        .await;
    handle
        .record_traffic_sample_with_status(
            "2026-05-20T00:05:00Z".parse().unwrap(),
            node,
            sample(160, 260),
            runtime(),
        )
        .await;

    let report = handle
        .node_traffic_report(
            node,
            TrafficWindow::Hours24,
            "2026-05-20T00:05:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    let bucket = report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:00:00Z")
        .unwrap();
    assert_eq!(bucket.uplink_bytes, Some(60));
    assert_eq!(bucket.downlink_bytes, Some(60));
    assert_eq!(bucket.total_bytes, Some(120));
    assert!(!bucket.complete);
    assert!(!report.summary.complete);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("traffic scope"))
    );

    let user_report = handle
        .user_traffic_report(
            uncounted_user,
            Some(node),
            TrafficWindow::Hours24,
            "2026-05-20T00:05:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    let user_bucket = user_report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:00:00Z")
        .unwrap();
    assert_eq!(user_bucket.total_bytes, Some(0));
    assert!(!user_bucket.complete);
    assert!(!user_report.summary.complete);
    assert!(
        user_report
            .warnings
            .iter()
            .any(|warning| warning.contains("traffic scope excludes"))
    );
}

#[tokio::test]
async fn counted_and_uncounted_memberships_of_one_user_keep_counted_lower_bound() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let node = xp_test_fixtures::label_node_a();
    let user = xp_test_fixtures::primary_user_id();
    let warning =
        "endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted"
            .to_string();
    let sample = |up: u64, down: u64| {
        collected_sample(
            vec![
                user_totals("membership-a", user, up, down),
                excluded_totals("membership-b", user),
            ],
            vec![warning.clone()],
        )
    };

    for (at, up, down) in [
        ("2026-05-20T00:00:00Z", 100, 200),
        ("2026-05-20T00:05:00Z", 160, 260),
    ] {
        handle
            .record_traffic_sample_with_status(
                at.parse().unwrap(),
                node,
                sample(up, down),
                runtime(),
            )
            .await;
    }

    let report = handle
        .user_traffic_report(
            user,
            Some(node),
            TrafficWindow::Hours24,
            "2026-05-20T00:05:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    let bucket = report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:00:00Z")
        .unwrap();
    assert_eq!(bucket.uplink_bytes, Some(60));
    assert_eq!(bucket.downlink_bytes, Some(60));
    assert_eq!(bucket.total_bytes, Some(120));
    assert!(!bucket.complete);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("membership-b"))
    );
}

#[tokio::test]
async fn lower_bound_reaches_daily_and_cycle_accumulators() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let node = xp_test_fixtures::label_node_a();
    let counted_user = xp_test_fixtures::primary_user_id();
    let uncounted_user = xp_test_fixtures::secondary_user_id();
    let cycle = TrafficCycleContext {
        start_at: xp_test_fixtures::timestamp_at20260501_t000000_z().to_owned(),
        end_at: xp_test_fixtures::timestamp_at20260601_t000000_z().to_owned(),
        mode: TrafficCycleMode::Monthly,
    };
    let mut user_cycles = BTreeMap::new();
    user_cycles.insert(counted_user.to_string(), cycle.clone());
    user_cycles.insert(uncounted_user.to_string(), cycle.clone());
    let warning =
        "endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted"
            .to_string();
    let sample = |up: u64, down: u64| {
        collected_sample_with_cycles(
            vec![
                user_totals("membership-a", counted_user, up, down),
                excluded_totals("membership-b", uncounted_user),
            ],
            vec![warning.clone()],
            cycle.clone(),
            user_cycles.clone(),
        )
    };

    // The third sample proves the daily/cycle accumulator keeps adding while the
    // bucket is already incomplete, which is the normal case for a scope-gap node.
    for (at, up, down) in [
        ("2026-05-20T00:00:00Z", 100, 200),
        ("2026-05-20T00:05:00Z", 160, 260),
        ("2026-05-20T00:10:00Z", 220, 320),
    ] {
        handle
            .record_traffic_sample_with_status(
                at.parse().unwrap(),
                node,
                sample(up, down),
                runtime(),
            )
            .await;
    }

    let report = handle
        .node_traffic_report(
            node,
            TrafficWindow::Days31,
            "2026-05-20T00:10:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    let day = report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:00:00Z")
        .unwrap();
    assert_eq!(day.uplink_bytes, Some(120));
    assert_eq!(day.downlink_bytes, Some(120));
    assert_eq!(day.total_bytes, Some(240));
    assert!(!day.complete);
    assert_eq!(report.summary.mode, "cycle");
    assert_eq!(report.summary.total_bytes, 240);
    assert!(!report.summary.complete);

    let user_report = handle
        .user_traffic_report(
            uncounted_user,
            Some(node),
            TrafficWindow::Days31,
            "2026-05-20T00:10:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(user_report.summary.mode, "cycle");
    assert_eq!(user_report.summary.total_bytes, 0);
    assert!(!user_report.summary.complete);
}

#[tokio::test]
async fn scope_gap_does_not_rewrite_retained_complete_buckets() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let node = xp_test_fixtures::label_node_a();
    let user = xp_test_fixtures::primary_user_id();
    let warning =
        "endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted"
            .to_string();

    let complete = |up: u64, down: u64| {
        collected_sample(
            vec![user_totals("membership-a", user, up, down)],
            Vec::new(),
        )
    };
    for (at, up, down) in [
        ("2026-05-20T00:00:00Z", 100, 200),
        ("2026-05-20T00:05:00Z", 160, 260),
    ] {
        handle
            .record_traffic_sample_with_status(
                at.parse().unwrap(),
                node,
                complete(up, down),
                runtime(),
            )
            .await;
    }
    handle
        .record_traffic_sample_with_status(
            "2026-05-20T00:10:00Z".parse().unwrap(),
            node,
            collected_sample(
                vec![
                    user_totals("membership-a", user, 220, 320),
                    excluded_totals("membership-b", user),
                ],
                vec![warning],
            ),
            runtime(),
        )
        .await;

    let report = handle
        .node_traffic_report(
            node,
            TrafficWindow::Hours24,
            "2026-05-20T00:10:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    let retained = report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:00:00Z")
        .unwrap();
    assert_eq!(retained.uplink_bytes, Some(60));
    assert_eq!(retained.downlink_bytes, Some(60));
    assert!(retained.complete);
    let gapped = report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:05:00Z")
        .unwrap();
    assert_eq!(gapped.uplink_bytes, Some(60));
    assert!(!gapped.complete);
}

#[tokio::test]
async fn excluded_membership_reentry_after_gap_does_not_overcount() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = NodeHistoryHandle::new(tmp.path().join("cache.json"));
    let node = xp_test_fixtures::label_node_a();
    let user = xp_test_fixtures::primary_user_id();
    let warning =
        "endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted"
            .to_string();

    let both = |up: u64, down: u64, ss_up: u64, ss_down: u64| {
        collected_sample(
            vec![
                user_totals("membership-a", user, up, down),
                user_totals("membership-b", user, ss_up, ss_down),
            ],
            Vec::new(),
        )
    };
    for (at, sample) in [
        ("2026-05-20T00:00:00Z", both(100, 200, 50, 50)),
        (
            "2026-05-20T00:05:00Z",
            collected_sample(
                vec![
                    user_totals("membership-a", user, 160, 260),
                    excluded_totals("membership-b", user),
                ],
                vec![warning.clone()],
            ),
        ),
        ("2026-05-20T00:10:00Z", both(220, 320, 150, 150)),
    ] {
        handle
            .record_traffic_sample_with_status(at.parse().unwrap(), node, sample, runtime())
            .await;
    }

    let report = handle
        .node_traffic_report(
            node,
            TrafficWindow::Hours24,
            "2026-05-20T00:10:00Z".parse().unwrap(),
        )
        .await
        .unwrap();
    // The excluded bucket is skipped, so the re-entry cannot diff against the old
    // baseline and invent traffic moved while the membership was uncounted.
    let reentry = report
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:05:00Z")
        .unwrap();
    assert_eq!(reentry.uplink_bytes, None);
    assert_eq!(reentry.downlink_bytes, None);
    assert!(!reentry.complete);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("membership-b") && warning.contains("gap"))
    );
}
