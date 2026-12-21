use super::*;

use tempfile::tempdir;

fn test_runtime_component(
    status: RuntimeStatus,
    last_ok_at: &'static str,
) -> ComponentRuntimeStatus {
    ComponentRuntimeStatus {
        component: RuntimeComponent::Xray,
        status,
        last_ok_at: Some(last_ok_at.to_owned()),
        last_fail_at: Some(xp_test_fixtures::earlier_timestamp().to_owned()),
        down_since: Some(xp_test_fixtures::earlier_timestamp().to_owned()),
        consecutive_failures: 0,
        recoveries_observed: 0,
        restart_attempts: 0,
        last_restart_at: Some(xp_test_fixtures::baseline_timestamp().to_owned()),
        last_restart_fail_at: Some(xp_test_fixtures::baseline_timestamp().to_owned()),
        last_sync_at: Some(xp_test_fixtures::baseline_timestamp().to_owned()),
        current_ipv4: None,
        current_ipv6: None,
        fast_mode_until: None,
        last_error: None,
    }
}

#[test]
fn probe_timestamps_do_not_require_runtime_persistence() {
    let previous = test_runtime_component(RuntimeStatus::Up, xp_test_fixtures::earlier_timestamp());
    let heartbeat_only =
        test_runtime_component(RuntimeStatus::Up, xp_test_fixtures::later_timestamp());
    assert!(!persisted_component_changed(&previous, &heartbeat_only));
    let changed = test_runtime_component(RuntimeStatus::Down, xp_test_fixtures::later_timestamp());
    assert!(persisted_component_changed(&previous, &changed));
}

#[test]
fn summary_rules_are_stable() {
    assert_eq!(
        compute_summary([RuntimeStatus::Up, RuntimeStatus::Up]),
        RuntimeSummaryStatus::Up
    );
    assert_eq!(
        compute_summary([RuntimeStatus::Down, RuntimeStatus::Down]),
        RuntimeSummaryStatus::Down
    );
    assert_eq!(
        compute_summary([RuntimeStatus::Up, RuntimeStatus::Down]),
        RuntimeSummaryStatus::Degraded
    );
    assert_eq!(
        compute_summary([RuntimeStatus::Unknown, RuntimeStatus::Up]),
        RuntimeSummaryStatus::Unknown
    );
    assert_eq!(
        compute_summary([RuntimeStatus::Degraded, RuntimeStatus::Up]),
        RuntimeSummaryStatus::Degraded
    );
    assert_eq!(
        compute_summary([RuntimeStatus::Disabled]),
        RuntimeSummaryStatus::Unknown
    );
}

#[tokio::test]
async fn status_transition_and_restart_events_are_recorded() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");
    let handle =
        NodeRuntimeHandle::test_new(path, "node-1".to_string(), true, true, IngressRuntime::Xray);

    let mut xray = XrayHealthSnapshot {
        status: XrayStatus::Up,
        ..XrayHealthSnapshot::default()
    };
    let cloudflared = CloudflaredHealthSnapshot {
        status: CloudflaredStatus::Up,
        ..CloudflaredHealthSnapshot::default()
    };

    handle
        .apply_probe_snapshots(
            Utc::now(),
            xray.clone(),
            cloudflared.clone(),
            DdnsStatusSnapshot::unknown(),
            None,
        )
        .await;

    xray.status = XrayStatus::Down;
    xray.restart_attempts = 1;
    xray.last_restart_at = Some(xp_test_fixtures::baseline_timestamp().parse().unwrap());
    handle
        .apply_probe_snapshots(
            Utc::now(),
            xray.clone(),
            cloudflared.clone(),
            DdnsStatusSnapshot::unknown(),
            None,
        )
        .await;

    let snapshot = handle.snapshot(20).await;
    assert!(
        snapshot
            .events
            .iter()
            .any(|event| event.kind == NodeRuntimeEventKind::StatusChanged
                && event.component == RuntimeComponent::Xray)
    );
    assert!(
        snapshot
            .events
            .iter()
            .any(|event| event.kind == NodeRuntimeEventKind::RestartRequested
                && event.component == RuntimeComponent::Xray)
    );
    assert_eq!(snapshot.recent_slots.len(), SLOT_WINDOW);
}

#[tokio::test]
async fn persisted_state_is_restored() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");

    let handle = NodeRuntimeHandle::test_new(
        path.clone(),
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::Xray,
    );
    handle
        .apply_probe_snapshots(
            Utc::now(),
            XrayHealthSnapshot {
                status: XrayStatus::Down,
                ..XrayHealthSnapshot::default()
            },
            CloudflaredHealthSnapshot {
                status: CloudflaredStatus::Disabled,
                ..CloudflaredHealthSnapshot::default()
            },
            DdnsStatusSnapshot::disabled(),
            None,
        )
        .await;

    let before = handle.snapshot(10).await;
    assert!(!before.events.is_empty());

    let restored = NodeRuntimeHandle::test_new(
        path,
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::Xray,
    );
    let after = restored.snapshot(10).await;
    assert!(!after.events.is_empty());
    assert_eq!(after.node_id, "node-1");
}

#[tokio::test]
async fn native_runtime_disables_xray_and_reports_ingress_health() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");
    let handle = NodeRuntimeHandle::test_new(
        path,
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::XpProxy,
    );

    handle
        .apply_probe_snapshots(
            Utc::now(),
            XrayHealthSnapshot {
                status: XrayStatus::Down,
                ..XrayHealthSnapshot::default()
            },
            CloudflaredHealthSnapshot {
                status: CloudflaredStatus::Disabled,
                ..CloudflaredHealthSnapshot::default()
            },
            DdnsStatusSnapshot::disabled(),
            Some(NativeProxyHealthSnapshot {
                status: RuntimeStatus::Up,
                last_ok_at: Some(Utc::now()),
                ..NativeProxyHealthSnapshot::default()
            }),
        )
        .await;

    let snapshot = handle.snapshot(10).await;
    let xray = snapshot
        .components
        .iter()
        .find(|component| component.component == RuntimeComponent::Xray)
        .expect("xray component");
    assert_eq!(xray.status, RuntimeStatus::Disabled);
    let ingress = snapshot.ingress_runtime.expect("ingress runtime");
    assert_eq!(ingress.runtime, "xp-proxy");
    assert_eq!(ingress.status, RuntimeStatus::Up);
    assert_eq!(snapshot.summary.status, RuntimeSummaryStatus::Up);
    assert_eq!(
        snapshot
            .recent_slots
            .last()
            .expect("current slot")
            .components,
        vec![
            NodeRuntimeSlotComponentStatus {
                component: "xp".to_string(),
                status: RuntimeStatus::Up,
            },
            NodeRuntimeSlotComponentStatus {
                component: "xp_proxy".to_string(),
                status: RuntimeStatus::Up,
            },
        ]
    );
}

#[tokio::test]
async fn runtime_slots_record_enabled_component_statuses_and_restore_them() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");
    let handle = NodeRuntimeHandle::test_new(
        path.clone(),
        "node-1".to_string(),
        true,
        true,
        IngressRuntime::Xray,
    );

    handle
        .apply_probe_snapshots(
            Utc::now(),
            XrayHealthSnapshot {
                status: XrayStatus::Down,
                ..XrayHealthSnapshot::default()
            },
            CloudflaredHealthSnapshot {
                status: CloudflaredStatus::Up,
                ..CloudflaredHealthSnapshot::default()
            },
            DdnsStatusSnapshot::unknown(),
            None,
        )
        .await;

    let expected = vec![
        NodeRuntimeSlotComponentStatus {
            component: "xp".to_string(),
            status: RuntimeStatus::Up,
        },
        NodeRuntimeSlotComponentStatus {
            component: "xray".to_string(),
            status: RuntimeStatus::Down,
        },
        NodeRuntimeSlotComponentStatus {
            component: "cloudflared".to_string(),
            status: RuntimeStatus::Up,
        },
        NodeRuntimeSlotComponentStatus {
            component: "ddns".to_string(),
            status: RuntimeStatus::Unknown,
        },
    ];
    assert_eq!(
        handle
            .snapshot(0)
            .await
            .recent_slots
            .last()
            .expect("current slot")
            .components,
        expected
    );

    let restored =
        NodeRuntimeHandle::test_new(path, "node-1".to_string(), true, true, IngressRuntime::Xray);
    assert_eq!(
        restored
            .snapshot(0)
            .await
            .recent_slots
            .last()
            .expect("restored current slot")
            .components,
        expected
    );
}

#[tokio::test]
async fn native_ingress_down_degrades_the_summary() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");
    let handle = NodeRuntimeHandle::test_new(
        path,
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::XpProxy,
    );

    handle
        .apply_probe_snapshots(
            Utc::now(),
            XrayHealthSnapshot {
                status: XrayStatus::Down,
                ..XrayHealthSnapshot::default()
            },
            CloudflaredHealthSnapshot {
                status: CloudflaredStatus::Disabled,
                ..CloudflaredHealthSnapshot::default()
            },
            DdnsStatusSnapshot::disabled(),
            Some(NativeProxyHealthSnapshot {
                status: RuntimeStatus::Down,
                consecutive_failures: 4,
                ..NativeProxyHealthSnapshot::default()
            }),
        )
        .await;

    assert_eq!(
        handle.snapshot(0).await.summary.status,
        RuntimeSummaryStatus::Degraded
    );
}

#[tokio::test]
async fn restoring_an_xray_failure_as_xp_proxy_disables_xray() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");
    let handle = NodeRuntimeHandle::test_new(
        path.clone(),
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::Xray,
    );
    handle
        .apply_probe_snapshots(
            Utc::now(),
            XrayHealthSnapshot {
                status: XrayStatus::Down,
                last_fail_at: Some(Utc::now()),
                down_since: Some(Utc::now()),
                consecutive_failures: 5,
                restart_attempts: 2,
                ..XrayHealthSnapshot::default()
            },
            CloudflaredHealthSnapshot {
                status: CloudflaredStatus::Disabled,
                ..CloudflaredHealthSnapshot::default()
            },
            DdnsStatusSnapshot::disabled(),
            None,
        )
        .await;
    drop(handle);

    let restored = NodeRuntimeHandle::test_new(
        path,
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::XpProxy,
    );
    let snapshot = restored.snapshot(0).await;
    let xray = snapshot
        .components
        .iter()
        .find(|component| component.component == RuntimeComponent::Xray)
        .expect("xray component");
    assert_eq!(xray.status, RuntimeStatus::Disabled);
    assert_eq!(xray.consecutive_failures, 0);
    assert!(xray.last_fail_at.is_none());
    assert!(xray.down_since.is_none());
    assert_ne!(snapshot.summary.status, RuntimeSummaryStatus::Down);
}

#[tokio::test]
async fn restoring_xp_proxy_as_xray_returns_xray_to_unknown() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("service_runtime.json");
    let handle = NodeRuntimeHandle::test_new(
        path.clone(),
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::XpProxy,
    );
    handle
        .apply_probe_snapshots(
            Utc::now(),
            XrayHealthSnapshot {
                status: XrayStatus::Down,
                ..XrayHealthSnapshot::default()
            },
            CloudflaredHealthSnapshot {
                status: CloudflaredStatus::Disabled,
                ..CloudflaredHealthSnapshot::default()
            },
            DdnsStatusSnapshot::disabled(),
            Some(NativeProxyHealthSnapshot {
                status: RuntimeStatus::Up,
                ..NativeProxyHealthSnapshot::default()
            }),
        )
        .await;
    drop(handle);

    let restored = NodeRuntimeHandle::test_new(
        path,
        "node-1".to_string(),
        false,
        false,
        IngressRuntime::Xray,
    );
    let snapshot = restored.snapshot(0).await;
    let xray = snapshot
        .components
        .iter()
        .find(|component| component.component == RuntimeComponent::Xray)
        .expect("xray component");
    assert_eq!(xray.status, RuntimeStatus::Unknown);
    assert_eq!(snapshot.ingress_runtime.expect("ingress").runtime, "xray");
}

#[test]
fn disabling_a_component_clears_failure_telemetry() {
    let mut xray = map_xray_component(XrayHealthSnapshot {
        status: XrayStatus::Down,
        last_fail_at: Some(Utc::now()),
        down_since: Some(Utc::now()),
        consecutive_failures: 5,
        restart_attempts: 2,
        ..XrayHealthSnapshot::default()
    });

    assert!(disable_component_status(&mut xray));
    assert_eq!(xray.status, RuntimeStatus::Disabled);
    assert_eq!(xray.consecutive_failures, 0);
    assert_eq!(xray.restart_attempts, 0);
    assert!(xray.last_fail_at.is_none());
    assert!(xray.down_since.is_none());
    assert!(!disable_component_status(&mut xray));
}
