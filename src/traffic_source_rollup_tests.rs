use crate::traffic_source::{SamplingState, TrafficSampling, TrafficSource};
use crate::{
    node_history::{NodeHistoryHandle, NodeTrafficSample, TrafficSample, TrafficWindow},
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
