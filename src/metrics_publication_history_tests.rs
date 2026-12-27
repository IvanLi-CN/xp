//! Tests for Prometheus history exporters and replay state.

use std::collections::BTreeMap;

use crate::metrics_publication::*;
use crate::resource_monitoring::Capability;

#[test]
fn resource_rollups_render_original_timestamps_and_quality_counts() {
    let rollup = crate::resource_monitoring::ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        bucket_start_unix_seconds: 1_765_000_020,
        expected_samples: 4,
        captured_samples: 3,
        capability: Capability::Partial,
        values: BTreeMap::from([(
            "domain.cpu_busy_percent".to_string(),
            crate::resource_monitoring::RollupValue {
                min: Some(1.0),
                mean: Some(2.0),
                max: Some(3.0),
                last: Some(4.0),
                counter_delta: None,
                capability: Capability::Supported,
            },
        )]),
    };
    let mut body = String::new();
    render_resource_rollups(&mut body, std::slice::from_ref(&rollup));
    assert!(body.contains(
        "xp_resource_samples_expected{metric=\"domain.cpu_busy_percent\"} 4 1765000020000"
    ));
    assert!(body.contains(
        "xp_resource_samples_captured{metric=\"domain.cpu_busy_percent\"} 3 1765000020000"
    ));
    assert!(body.contains(concat!(
        "xp_resource_metric_capability{metric=\"domain.cpu_busy_percent\",",
        "capability=\"supported\"} 1 1765000020000"
    )));
    assert!(body.contains(concat!(
        "xp_resource_metric_capability{metric=\"domain.cpu_busy_percent\",",
        "capability=\"partial\"} 0 1765000020000"
    )));
    assert!(body.contains(concat!(
        "xp_resource_metric_capability{metric=\"domain.cpu_busy_percent\",",
        "capability=\"unsupported\"} 0 1765000020000"
    )));
    assert!(body.contains("xp_resource_rollup_capability{capability=\"partial\"} 1 1765000020000"));
    assert!(body.contains(
        "xp_resource_minute{metric=\"domain.cpu_busy_percent\",stat=\"last\"} 4 1765000020000"
    ));
    assert!(body.contains(
        "xp_resource_minute{metric=\"domain.cpu_busy_percent\",stat=\"min\"} 1 1765000020000"
    ));
}

#[test]
fn replay_state_emits_each_closed_bucket_once() {
    let mut replay = MetricsReplayState::default();
    let first = crate::resource_monitoring::ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        bucket_start_unix_seconds: 1_765_000_020,
        expected_samples: 4,
        captured_samples: 4,
        capability: Capability::Supported,
        values: BTreeMap::new(),
    };
    let second = crate::resource_monitoring::ResourceRollup {
        bucket_start_unix_seconds: 1_765_000_080,
        ..first.clone()
    };
    assert_eq!(
        replay
            .take_new_resource_rollups(std::slice::from_ref(&first))
            .len(),
        1
    );
    assert!(
        replay
            .take_new_resource_rollups(std::slice::from_ref(&first))
            .is_empty()
    );
    let selected = replay.take_new_resource_rollups(&[first, second]);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].bucket_start_unix_seconds, 1_765_000_080);
}

#[test]
fn runtime_status_renders_component_and_summary_gauges() {
    let summary_at = xp_test_fixtures::baseline_timestamp();
    let component_at = xp_test_fixtures::recent_timestamp();
    let runtime: crate::node_runtime::LocalNodeRuntimeSnapshot =
        serde_json::from_value(serde_json::json!({
            "node_id": xp_test_fixtures::primary_node_id(),
            "summary": {"status": "up", "updated_at": summary_at},
            "components": [{
                "component": "xp",
                "status": "up",
                "last_ok_at": component_at,
                "last_fail_at": null,
                "down_since": null,
                "consecutive_failures": 0,
                "recoveries_observed": 0,
                "restart_attempts": 0,
                "last_restart_at": null,
                "last_restart_fail_at": null,
                "last_sync_at": null,
                "current_ipv4": null,
                "current_ipv6": null,
                "fast_mode_until": null,
                "last_error": null
            }],
            "ingress_runtime": null,
            "recent_slots": [],
            "events": []
        }))
        .unwrap();
    let mut body = String::new();
    render_runtime_status(&mut body, &runtime);
    assert!(body.contains("xp_runtime_component_status{component=\"xp\",status=\"up\"} 1\n"));
    assert!(body.contains("xp_runtime_summary_status{status=\"up\"} 1\n"));
}

#[test]
fn runtime_restart_event_timestamp_is_exported() {
    let occurred_at = xp_test_fixtures::recent_timestamp();
    let occurred_unix = chrono::DateTime::parse_from_rfc3339(occurred_at)
        .unwrap()
        .timestamp();
    let runtime: crate::node_runtime::LocalNodeRuntimeSnapshot =
        serde_json::from_value(serde_json::json!({
            "node_id": xp_test_fixtures::primary_node_id(),
            "summary": {"status": "up", "updated_at": occurred_at},
            "components": [],
            "ingress_runtime": null,
            "recent_slots": [],
            "events": [{
                "event_id": "evt-restart",
                "occurred_at": occurred_at,
                "component": "xray",
                "kind": "restart_requested",
                "message": "xray restart requested",
                "from_status": null,
                "to_status": "up"
            }]
        }))
        .unwrap();
    let mut body = String::new();
    render_runtime_status(&mut body, &runtime);
    assert!(body.contains(&format!(
        concat!(
            "xp_runtime_component_event_timestamp_seconds{{",
            "component=\"xray\",kind=\"restart_requested\",status=\"up\"}} {occurred_unix}"
        ),
        occurred_unix = occurred_unix
    )));
}

#[test]
fn replay_state_persists_watermark_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metrics-replay.json");
    let rollup = crate::resource_monitoring::ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        bucket_start_unix_seconds: 1_765_000_020,
        expected_samples: 4,
        captured_samples: 4,
        capability: Capability::Supported,
        values: BTreeMap::new(),
    };
    let mut state = MetricsReplayState::load(path.clone());
    assert_eq!(
        state
            .take_new_resource_rollups(std::slice::from_ref(&rollup))
            .len(),
        1
    );
    assert!(path.exists());

    let mut restarted = MetricsReplayState::load(path);
    assert!(
        restarted
            .take_new_resource_rollups(std::slice::from_ref(&rollup))
            .is_empty()
    );
    let next = crate::resource_monitoring::ResourceRollup {
        bucket_start_unix_seconds: 1_765_000_080,
        ..rollup
    };
    assert_eq!(restarted.take_new_resource_rollups(&[next]).len(), 1);
}

#[test]
fn endpoint_probe_metrics_use_observation_timestamp_and_bounded_labels() {
    let mut body = String::new();
    render_endpoint_probe_metrics(
        &mut body,
        &[EndpointProbePoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
            ok: true,
            skipped: false,
            latency_ms: xp_test_fixtures::optional_low_latency(),
            checked_at_unix_seconds: 1_765_000_020,
        }],
    );
    let endpoint = xp_test_fixtures::primary_endpoint_id();
    let latency = xp_test_fixtures::optional_low_latency().unwrap();
    assert!(body.contains(&format!(
        "xp_endpoint_probe_success{{endpoint_id=\"{endpoint}\"}} 1 1765000020000"
    )));
    assert!(body.contains(&format!(
        "xp_endpoint_probe_latency_ms{{endpoint_id=\"{endpoint}\"}} {latency} 1765000020000"
    )));
    assert!(!body.contains("node=\""));
}

#[test]
fn service_monitor_metrics_use_monitor_label_and_observation_timestamp() {
    let mut body = String::new();
    render_service_monitor_metrics(
        &mut body,
        &[ServiceMonitorPoint {
            monitor_id: "monitor-a".to_string(),
            result: "success".to_string(),
            latency_ms: xp_test_fixtures::optional_low_latency(),
            observed_at_unix_seconds: 1_765_000_020,
            slot_unix_seconds: 1_765_000_000,
            expected_observers: 2,
        }],
    );
    assert!(body.contains(
        "xp_service_monitor_result{monitor_id=\"monitor-a\",result=\"success\"} 1 1765000020000"
    ));
    assert!(body.contains(
        "xp_service_monitor_expected_observers{monitor_id=\"monitor-a\"} 2 1765000020000"
    ));
    assert!(
        body.contains("xp_service_monitor_expected_slot{monitor_id=\"monitor-a\"} 2 1765000000000")
    );
}

#[test]
fn resource_alert_metrics_keep_bounded_labels_and_alert_timestamp() {
    let mut body = String::new();
    render_resource_alerts(
        &mut body,
        &[crate::resource_monitoring::ResourceAlert {
            id: "node-a:node.cpu_busy_percent".to_string(),
            alert_type: "resource_threshold".to_string(),
            node_id: xp_test_fixtures::primary_node_id().to_string(),
            scope: "node".to_string(),
            metric: "cpu_busy_percent".to_string(),
            severity: "critical".to_string(),
            opened_at: "2026-01-01T00:00:00Z".to_string(),
            latest_bucket_start_unix_seconds: 1_765_000_020,
        }],
    );
    assert!(body.contains(concat!(
        "xp_resource_alert{metric=\"cpu_busy_percent\",scope=\"node\",",
        "severity=\"critical\"} 1 1765000020000"
    )));
    assert!(body.contains(concat!(
        "xp_resource_alert_opened_timestamp_seconds{metric=\"cpu_busy_percent\",",
        "scope=\"node\",severity=\"critical\"} 1767225600 1765000020000"
    )));
}

#[test]
fn traffic_metrics_render_bucket_deltas_with_original_timestamps() {
    let traffic = crate::node_history::NodeTrafficRollupSnapshot {
        five_minute: vec![crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000400000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
            uplink_bytes: Some(120),
            downlink_bytes: Some(240),
            complete: true,
            warnings: Vec::new(),
        }],
        cycle: Some(crate::node_history::TrafficCycleAccumulator {
            mode: "monthly".to_string(),
            start_at: xp_test_fixtures::baseline_timestamp().to_string(),
            end_at: xp_test_fixtures::recent_timestamp().to_string(),
            uplink_bytes: 1000,
            downlink_bytes: 2000,
            complete: true,
            tracking_since: xp_test_fixtures::baseline_timestamp().to_string(),
            warnings: Vec::new(),
        }),
        last_sample_at: Some(xp_test_fixtures::baseline_timestamp().to_owned()),
        ..Default::default()
    };
    let sampling =
        crate::traffic_source::TrafficSampling::active(crate::traffic_source::TrafficSource::Xray);
    let mut body = String::new();
    render_traffic_history(&mut body, Some(&traffic), Some(&sampling));
    let bucket_end_ms =
        chrono::DateTime::parse_from_rfc3339(xp_test_fixtures::timestamp_at20240101_t000500000_z())
            .unwrap()
            .timestamp_millis();
    let cycle_start = chrono::DateTime::parse_from_rfc3339(xp_test_fixtures::baseline_timestamp())
        .unwrap()
        .timestamp();
    let cycle_end = chrono::DateTime::parse_from_rfc3339(xp_test_fixtures::recent_timestamp())
        .unwrap()
        .timestamp();
    assert!(body.contains("xp_traffic_source_state{state=\"active\",source=\"xray\"} 1"));
    assert!(body.contains(&format!(
        "xp_traffic_uplink_bytes_delta{{resolution=\"5m\"}} 120 {bucket_end_ms}"
    )));
    assert!(body.contains(&format!(
        "xp_traffic_bucket_complete{{resolution=\"5m\"}} 1 {bucket_end_ms}"
    )));
    assert!(body.lines().any(|line| line
        == format!("xp_traffic_cycle_start_timestamp_seconds{{mode=\"monthly\"}} {cycle_start}")));
    assert!(body.lines().any(|line| line
        == format!("xp_traffic_cycle_end_timestamp_seconds{{mode=\"monthly\"}} {cycle_end}")));
    assert!(
        body.lines()
            .any(|line| line == "xp_traffic_last_sample_timestamp_seconds 1704067200")
    );
}

#[test]
fn resource_rollups_emit_bounded_mount_labels_for_filesystem_metrics() {
    let rollup = crate::resource_monitoring::ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        bucket_start_unix_seconds: 1_765_000_020,
        expected_samples: 4,
        captured_samples: 4,
        capability: Capability::Supported,
        values: BTreeMap::from([(
            "domain.filesystem.root.used_percent".to_string(),
            crate::resource_monitoring::RollupValue {
                min: Some(10.0),
                mean: Some(20.0),
                max: Some(30.0),
                last: Some(25.0),
                counter_delta: None,
                capability: Capability::Supported,
            },
        )]),
    };
    let mut body = String::new();
    render_resource_rollups(&mut body, std::slice::from_ref(&rollup));
    assert!(body.contains(concat!(
        "xp_resource_minute{metric=\"filesystem.used_percent\",mount=\"root\",",
        "stat=\"last\"} 25 1765000020000"
    )));
    assert!(body.contains(concat!(
        "xp_resource_samples_expected{metric=\"filesystem.used_percent\",",
        "mount=\"root\"} 4 1765000020000"
    )));
    assert!(!body.contains("metric=\"domain.filesystem.root.used_percent\""));
}

#[test]
fn inbound_ip_metrics_export_node_level_counts_only() {
    let mut body = String::new();
    render_inbound_ip_history(
        &mut body,
        &[crate::inbound_ip_usage::InboundIpUsageSeriesPoint {
            minute: "2026-01-01T00:00:00Z".to_string(),
            count: 7,
        }],
        false,
    );
    assert!(body.contains("xp_inbound_unique_ips 7 1767225600000"));
    assert!(body.contains("xp_inbound_online_stats_available 1"));
    assert!(!body.contains("ip=\""));
}

#[test]
fn replay_state_marks_overflow_and_truncates_oldest() {
    let mut replay = MetricsReplayState::default();
    let rollups = (0..62)
        .map(|index| crate::resource_monitoring::ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_string(),
            bucket_start_unix_seconds: 1_765_000_020 + i64::from(index) * 60,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: BTreeMap::new(),
        })
        .collect::<Vec<_>>();
    let selected = replay.take_new_resource_rollups(&rollups);
    assert_eq!(selected.len(), 61);
    assert_eq!(selected[0].bucket_start_unix_seconds, 1_765_000_080);
    let (resource, traffic, inbound) = replay.take_overflow_flags();
    assert!(resource);
    assert!(!traffic);
    assert!(!inbound);
    assert!(!replay.take_overflow_flags().0);
}

#[test]
fn replay_state_does_not_mark_steady_state_resource_overflow() {
    let rollups = (0..61)
        .map(|index| crate::resource_monitoring::ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_string(),
            bucket_start_unix_seconds: 1_765_000_020 + i64::from(index) * 60,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: BTreeMap::new(),
        })
        .collect::<Vec<_>>();
    let mut replay = MetricsReplayState::default();
    assert_eq!(replay.take_new_resource_rollups(&rollups).len(), 61);
    assert!(!replay.take_overflow_flags().0);
    let next = crate::resource_monitoring::ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        bucket_start_unix_seconds: 1_765_000_020 + 61 * 60,
        expected_samples: 4,
        captured_samples: 4,
        capability: Capability::Supported,
        values: BTreeMap::new(),
    };
    let selected = replay.take_new_resource_rollups(&[next]);
    assert_eq!(selected.len(), 1);
    assert!(!replay.take_overflow_flags().0);
}

#[test]
fn replay_state_does_not_mark_overflow_for_timestamp_gaps() {
    let first = crate::resource_monitoring::ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        bucket_start_unix_seconds: 1_765_000_020,
        expected_samples: 4,
        captured_samples: 4,
        capability: Capability::Supported,
        values: BTreeMap::new(),
    };
    let mut later = first.clone();
    later.bucket_start_unix_seconds += 600;
    let mut replay = MetricsReplayState::default();
    assert_eq!(replay.take_new_resource_rollups(&[first]).len(), 1);
    assert_eq!(replay.take_new_resource_rollups(&[later]).len(), 1);
    assert!(!replay.take_overflow_flags().0);

    let first_traffic = crate::node_history::NodeTrafficRollupSnapshot {
        five_minute: vec![crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000400000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        }],
        ..Default::default()
    };
    let later_traffic = crate::node_history::NodeTrafficRollupSnapshot {
        five_minute: vec![crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001400000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001500000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        }],
        ..Default::default()
    };
    let mut traffic_replay = MetricsReplayState::default();
    assert_eq!(
        traffic_replay
            .take_new_traffic_buckets(Some(&first_traffic))
            .unwrap()
            .five_minute
            .len(),
        1
    );
    assert_eq!(
        traffic_replay
            .take_new_traffic_buckets(Some(&later_traffic))
            .unwrap()
            .five_minute
            .len(),
        1
    );
    assert!(!traffic_replay.take_overflow_flags().1);

    let point = |minute: &str| crate::inbound_ip_usage::InboundIpUsageSeriesPoint {
        minute: minute.to_string(),
        count: 1,
    };
    let mut inbound_replay = MetricsReplayState::default();
    assert_eq!(
        inbound_replay
            .take_new_inbound_ip_samples(&[point(
                xp_test_fixtures::timestamp_at20240101_t000400000_z()
            )])
            .len(),
        1
    );
    assert_eq!(
        inbound_replay
            .take_new_inbound_ip_samples(&[point(
                xp_test_fixtures::timestamp_at20240101_t001400000_z()
            )])
            .len(),
        1
    );
    assert!(!inbound_replay.take_overflow_flags().2);
}

#[test]
fn replay_state_caps_traffic_buckets_to_one_hour() {
    let buckets = vec![
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000400000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000600000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000600000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000700000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000700000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000800000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000800000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t000900000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t000900000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001000000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001000000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001100000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001100000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001200000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001200000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001300000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001300000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001400000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001400000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001500000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001500000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t001600000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
        crate::node_history::NodeTrafficBucket {
            start_at: xp_test_fixtures::timestamp_at20240101_t001600000_z().to_string(),
            end_at: xp_test_fixtures::timestamp_at20240101_t002100000_z().to_string(),
            uplink_bytes: Some(1),
            downlink_bytes: Some(1),
            complete: true,
            warnings: Vec::new(),
        },
    ];
    let traffic = crate::node_history::NodeTrafficRollupSnapshot {
        five_minute: buckets,
        ..Default::default()
    };
    let mut replay = MetricsReplayState::default();
    let selected = replay.take_new_traffic_buckets(Some(&traffic)).unwrap();
    assert_eq!(selected.five_minute.len(), 12);
    assert_eq!(
        selected.five_minute[0].start_at,
        xp_test_fixtures::timestamp_at20240101_t000500000_z()
    );
    assert!(replay.take_overflow_flags().1);
}

#[test]
fn replay_state_emits_only_new_traffic_buckets() {
    let first_bucket = crate::node_history::NodeTrafficBucket {
        start_at: xp_test_fixtures::timestamp_at20240101_t000400000_z().to_string(),
        end_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
        uplink_bytes: Some(1),
        downlink_bytes: Some(1),
        complete: true,
        warnings: Vec::new(),
    };
    let second_bucket = crate::node_history::NodeTrafficBucket {
        start_at: xp_test_fixtures::timestamp_at20240101_t000500000_z().to_string(),
        end_at: xp_test_fixtures::timestamp_at20240101_t000600000_z().to_string(),
        uplink_bytes: Some(1),
        downlink_bytes: Some(1),
        complete: true,
        warnings: Vec::new(),
    };
    let third_bucket = crate::node_history::NodeTrafficBucket {
        start_at: xp_test_fixtures::timestamp_at20240101_t000600000_z().to_string(),
        end_at: xp_test_fixtures::timestamp_at20240101_t000700000_z().to_string(),
        uplink_bytes: Some(1),
        downlink_bytes: Some(1),
        complete: true,
        warnings: Vec::new(),
    };
    let mut replay = MetricsReplayState::default();
    let first = crate::node_history::NodeTrafficRollupSnapshot {
        five_minute: vec![first_bucket.clone(), second_bucket.clone()],
        ..Default::default()
    };
    let selected = replay.take_new_traffic_buckets(Some(&first)).unwrap();
    assert_eq!(selected.five_minute.len(), 2);
    let second = crate::node_history::NodeTrafficRollupSnapshot {
        five_minute: vec![
            first_bucket.clone(),
            second_bucket.clone(),
            third_bucket.clone(),
        ],
        ..Default::default()
    };
    let selected = replay.take_new_traffic_buckets(Some(&second)).unwrap();
    assert_eq!(selected.five_minute.len(), 1);
    assert_eq!(selected.five_minute[0].start_at, third_bucket.start_at);
}

#[test]
fn replay_state_caps_inbound_ip_samples_to_recent_minutes() {
    let samples = (0..65)
        .map(|index| crate::inbound_ip_usage::InboundIpUsageSeriesPoint {
            minute: chrono::DateTime::<chrono::Utc>::from_timestamp(
                1_765_000_000 + i64::from(index) * 60,
                0,
            )
            .unwrap()
            .to_rfc3339(),
            count: 1,
        })
        .collect::<Vec<_>>();
    let mut replay = MetricsReplayState::default();
    let selected = replay.take_new_inbound_ip_samples(&samples);
    assert_eq!(selected.len(), 60);
    assert_eq!(selected[0].minute, samples[5].minute);
    let (_, _, inbound_ip) = replay.take_overflow_flags();
    assert!(inbound_ip);
    assert!(replay.take_new_inbound_ip_samples(&samples).is_empty());
}

#[test]
fn replay_state_load_keeps_newest_resource_buckets() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metrics-replay.json");
    let rollups = (0..62)
        .map(|index| crate::resource_monitoring::ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_string(),
            bucket_start_unix_seconds: 1_765_000_020 + i64::from(index) * 60,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: BTreeMap::new(),
        })
        .collect::<Vec<_>>();
    let payload = serde_json::json!({
        "last_resource_bucket": 0,
        "resource_rollups": rollups,
    });
    std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
    let mut replay = MetricsReplayState::load(path);
    let selected = replay.take_new_resource_rollups(&[]);
    assert_eq!(selected.len(), 61);
    assert_eq!(selected[0].bucket_start_unix_seconds, 1_765_000_080);
    assert!(replay.take_overflow_flags().0);
}

#[test]
fn replay_overflow_marker_only_emits_flagged_streams() {
    let mut body = String::new();
    render_replay_overflow(&mut body, false, true, false);
    assert!(body.contains("xp_metrics_replay_overflow{stream=\"traffic\"} 1"));
    assert!(!body.contains("stream=\"resource\""));
    assert!(!body.contains("stream=\"inbound_ip\""));
    let mut empty = String::new();
    render_replay_overflow(&mut empty, false, false, false);
    assert!(empty.is_empty());
}

#[test]
fn tcp_minute_metrics_omit_subjects_and_report_quality() {
    let minute = crate::tcp_connection_history::StoredMinute {
        minute: chrono::DateTime::parse_from_rfc3339(xp_test_fixtures::baseline_timestamp())
            .unwrap()
            .with_timezone(&chrono::Utc),
        total: 7,
        truncated: true,
        partial: true,
        classes_observed: vec![crate::tcp_connection_history::ConnectionClass::Inbound],
        counts: BTreeMap::from([
            (
                (
                    crate::tcp_connection_history::ConnectionClass::Inbound,
                    "subject-a".to_string(),
                ),
                3,
            ),
            (
                (
                    crate::tcp_connection_history::ConnectionClass::Inbound,
                    "subject-b".to_string(),
                ),
                4,
            ),
        ]),
    };
    let mut body = String::new();
    render_tcp_connection_minute(&mut body, Some(&minute));
    let timestamp_ms = minute.minute.timestamp() * 1_000;
    assert!(body.contains(&format!("xp_tcp_connections 7 {timestamp_ms}")));
    assert!(body.contains(&format!(
        "xp_tcp_connections_class{{class=\"inbound\"}} 7 {timestamp_ms}"
    )));
    assert!(body.contains(&format!("xp_tcp_connections_truncated 1 {timestamp_ms}")));
    assert!(body.contains(&format!("xp_tcp_connections_partial 1 {timestamp_ms}")));
    assert!(!body.contains("subject"));
}

#[test]
fn endpoint_probe_skipped_metric_is_emitted() {
    let mut body = String::new();
    render_endpoint_probe_metrics(
        &mut body,
        &[EndpointProbePoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().to_string(),
            ok: false,
            skipped: true,
            latency_ms: xp_test_fixtures::none(),
            checked_at_unix_seconds: 1_765_000_020,
        }],
    );
    let endpoint = xp_test_fixtures::primary_endpoint_id();
    assert!(body.contains(&format!(
        "xp_endpoint_probe_success{{endpoint_id=\"{endpoint}\"}} 0 1765000020000"
    )));
    assert!(body.contains(&format!(
        "xp_endpoint_probe_skipped{{endpoint_id=\"{endpoint}\"}} 1 1765000020000"
    )));
    assert!(!body.contains("xp_endpoint_probe_latency_ms"));
}

#[test]
fn service_monitor_capture_gap_slots_and_truncation_render() {
    let mut body = String::new();
    render_service_monitor_metrics_with_capture_gaps(
        &mut body,
        &[],
        &[ServiceMonitorExpectedSlot {
            monitor_id: "monitor-a".to_string(),
            slot_unix_seconds: 1_765_000_000,
            expected_observers: 2,
        }],
        &["monitor-a".to_string()],
    );
    assert!(
        body.contains("xp_service_monitor_expected_slot{monitor_id=\"monitor-a\"} 2 1765000000000")
    );
    assert!(body.contains("xp_service_monitor_capture_gap_truncated{monitor_id=\"monitor-a\"} 1"));
    assert!(!body.contains("xp_service_monitor_result"));
}

#[test]
fn service_monitor_expected_slots_render_in_timestamp_order() {
    let mut body = String::new();
    render_service_monitor_metrics_with_capture_gaps(
        &mut body,
        &[ServiceMonitorPoint {
            monitor_id: "monitor-a".to_string(),
            result: "success".to_string(),
            latency_ms: xp_test_fixtures::none(),
            observed_at_unix_seconds: 1_765_000_320,
            slot_unix_seconds: 1_765_000_300,
            expected_observers: 2,
        }],
        &[
            ServiceMonitorExpectedSlot {
                monitor_id: "monitor-a".to_string(),
                slot_unix_seconds: 1_765_000_000,
                expected_observers: 1,
            },
            ServiceMonitorExpectedSlot {
                monitor_id: "monitor-a".to_string(),
                slot_unix_seconds: 1_765_000_120,
                expected_observers: 1,
            },
            ServiceMonitorExpectedSlot {
                monitor_id: "monitor-a".to_string(),
                slot_unix_seconds: 1_765_000_300,
                expected_observers: 1,
            },
        ],
        &[],
    );
    let first = body
        .find("xp_service_monitor_expected_slot{monitor_id=\"monitor-a\"} 1 1765000000000")
        .expect("oldest slot");
    let second = body
        .find("xp_service_monitor_expected_slot{monitor_id=\"monitor-a\"} 1 1765000120000")
        .expect("middle slot");
    let latest = body
        .find("xp_service_monitor_expected_slot{monitor_id=\"monitor-a\"} 2 1765000300000")
        .expect("latest point overrides duplicate gap slot");
    assert!(first < second && second < latest, "{body}");
    assert_eq!(
        body.matches("xp_service_monitor_expected_slot{").count(),
        3,
        "duplicate slot must be deduplicated: {body}"
    );
}
