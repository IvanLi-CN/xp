use super::*;
use crate::resource_monitoring::resource_monitoring_collector::unsupported_runtime;

fn snapshot(value: f64) -> ResourceSnapshot {
    let mut snapshot = unsupported_snapshot("node-a");
    snapshot.domain.cpu_busy_percent = Measurement::supported(value);
    snapshot
}

#[test]
fn resource_wire_shape_rejects_unknown_semantic_states() {
    let mut invalid_capture = snapshot(10.0);
    assert!(invalid_capture.validate_wire_shape().is_ok());

    invalid_capture.capture_state = "unknown".to_string();
    assert_eq!(
        invalid_capture.validate_wire_shape(),
        Err("resource_capture_state_invalid")
    );

    let mut invalid_runtime = snapshot(10.0);
    invalid_runtime.runtimes[0].state = "running".to_string();
    assert_eq!(
        invalid_runtime.validate_wire_shape(),
        Err("resource_runtime_state_invalid")
    );

    let mut duplicate_role = snapshot(10.0);
    let runtime = duplicate_role.runtimes[0].clone();
    duplicate_role.runtimes.push(runtime);
    assert_eq!(
        duplicate_role.validate_wire_shape(),
        Err("resource_runtime_role_duplicate")
    );
}

#[test]
fn resource_series_wire_shape_requires_requested_identity() {
    let recent = ResourceRecentSeries {
        metric: "cpu_percent".to_string(),
        role: Some(ResourceRole::Xp),
        resolution: "15s".to_string(),
        points: Vec::new(),
        truncated: false,
    };
    assert!(
        recent
            .validate_wire_shape("cpu_percent", Some(ResourceRole::Xp))
            .is_ok()
    );
    assert_eq!(
        recent.validate_wire_shape("rss_bytes", Some(ResourceRole::Xp)),
        Err("resource_series_identity_mismatch")
    );

    let history = ResourceHistoryResponse {
        metric: "cpu_percent".to_string(),
        role: Some(ResourceRole::Xp),
        resolution: "1m".to_string(),
        quality: "complete".to_string(),
        coverage: None,
        watermark: None,
        gaps: Vec::new(),
        freshness_seconds: None,
        truncated: false,
        points: Vec::new(),
    };
    assert!(
        history
            .validate_wire_shape("cpu_percent", Some(ResourceRole::Xp))
            .is_ok()
    );
    let mut invalid = history.clone();
    invalid.quality = "unknown".to_string();
    assert_eq!(
        invalid.validate_wire_shape("cpu_percent", Some(ResourceRole::Xp)),
        Err("resource_history_quality_invalid")
    );
}

fn xp_proxy_snapshot() -> ResourceSnapshot {
    let mut snapshot = snapshot(10.0);
    for runtime in &mut snapshot.runtimes {
        if runtime.role == ResourceRole::Xray {
            runtime.role = ResourceRole::XpProxy;
        }
    }
    snapshot
}

#[test]
fn xp_proxy_role_round_trips_through_the_compact_wire() {
    let mut snapshot = xp_proxy_snapshot();
    snapshot.runtimes[1].state = "managed".to_string();
    snapshot.runtimes[1].capability = Capability::Supported;
    snapshot.runtimes[1].metrics = unsupported_runtime("proc_process_unreadable");
    assert!(snapshot.validate_wire_shape().is_ok());

    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&snapshot, 60).is_none());
    let rollup = accumulator.add(&snapshot, 120).unwrap();
    let payload = ResourceHistoryPayload::Rollup {
        resolution: "1m".to_string(),
        rollup,
    };
    let encoded = serde_json::to_vec(&payload).unwrap();
    let decoded: ResourceHistoryPayload = serde_json::from_slice(&encoded).unwrap();
    let ResourceHistoryPayload::Rollup { rollup, .. } = decoded else {
        panic!("expected rollup payload");
    };
    assert!(rollup.values.contains_key("xp_proxy.cpu_percent"));
    assert!(rollup.values.contains_key("xp_proxy.pss_bytes"));
}

#[test]
fn legacy_ingress_view_replaces_xp_proxy_with_disabled_xray() {
    let mut snapshot = xp_proxy_snapshot();
    snapshot.capability = Capability::Supported;
    let legacy = snapshot.into_legacy_ingress_view();
    assert!(legacy.validate_wire_shape().is_ok());
    let xray = legacy
        .runtimes
        .iter()
        .find(|runtime| runtime.role == ResourceRole::Xray)
        .expect("legacy xray role");
    assert_eq!(xray.state, "not_managed");
    assert_eq!(xray.capability, Capability::Unsupported);
    assert_eq!(
        xray.metrics.cpu_percent.reason_code.as_deref(),
        Some("runtime_not_managed")
    );
    assert_eq!(legacy.capability, Capability::Partial);
}

#[test]
fn snapshot_rejects_ambiguous_or_container_xp_proxy_roles() {
    let mut ambiguous = xp_proxy_snapshot();
    ambiguous
        .runtimes
        .push(unsupported_snapshot("node-a").runtimes[1].clone());
    assert_eq!(
        ambiguous.validate_wire_shape(),
        Err("resource_runtime_role_ambiguous")
    );

    let mut container = xp_proxy_snapshot();
    container.resource_domain = ResourceDomain::Cgroup;
    assert_eq!(
        container.validate_wire_shape(),
        Err("resource_runtime_role_invalid_domain")
    );
}

#[test]
fn legacy_history_delivery_strips_only_the_xp_proxy_role() {
    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&xp_proxy_snapshot(), 60).is_none());
    let mut rollup = accumulator.add(&xp_proxy_snapshot(), 120).unwrap();
    assert!(rollup.values.contains_key("xp_proxy.cpu_percent"));
    assert!(rollup.values.contains_key("xp.cpu_percent"));
    rollup.strip_xp_proxy_role();
    assert!(!rollup.values.contains_key("xp_proxy.cpu_percent"));
    assert!(rollup.values.contains_key("xp.cpu_percent"));
    assert!(rollup.values.contains_key("domain.cpu_busy_percent"));
}

#[test]
fn rollup_records_expected_and_captured_samples() {
    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&snapshot(10.0), 60).is_none());
    assert!(accumulator.add(&snapshot(20.0), 60).is_none());
    let rollup = accumulator.add(&snapshot(30.0), 120).unwrap();
    assert_eq!(rollup.expected_samples, 4);
    assert_eq!(rollup.captured_samples, 2);
    let value = rollup.values.get("domain.cpu_busy_percent").unwrap();
    assert_eq!(value.min, Some(10.0));
    assert_eq!(value.max, Some(20.0));
    assert_eq!(value.mean, Some(15.0));
}

#[test]
fn history_payload_budget_is_resolution_specific() {
    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&snapshot(10.0), 60).is_none());
    assert!(accumulator.add(&snapshot(20.0), 60).is_none());
    let rollup = accumulator.add(&snapshot(30.0), 120).unwrap();
    let payload = ResourceHistoryPayload::Rollup {
        resolution: "1m".to_string(),
        rollup,
    };
    assert!(payload.validate_budget().is_ok());
    let mut hourly = payload.clone();
    if let ResourceHistoryPayload::Rollup { resolution, .. } = &mut hourly {
        *resolution = "1h".to_string();
    }
    assert!(hourly.validate_budget().is_ok());
    let mut invalid = payload;
    if let ResourceHistoryPayload::Rollup { resolution, .. } = &mut invalid {
        *resolution = "5m".to_string();
    }
    assert_eq!(
        invalid.validate_budget(),
        Err("resource_resolution_unsupported")
    );
}

#[test]
fn compact_history_payload_round_trips_unavailable_capabilities() {
    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&snapshot(10.0), 60).is_none());
    assert!(accumulator.add(&snapshot(20.0), 60).is_none());
    let rollup = accumulator.add(&snapshot(30.0), 120).unwrap();
    let payload = ResourceHistoryPayload::Rollup {
        resolution: "1m".to_string(),
        rollup,
    };
    let encoded = serde_json::to_vec(&payload).unwrap();
    assert!(encoded.len() <= RESOURCE_MINUTE_PAYLOAD_LIMIT);
    let decoded: ResourceHistoryPayload = serde_json::from_slice(&encoded).unwrap();
    let ResourceHistoryPayload::Rollup { rollup, .. } = decoded else {
        panic!("expected rollup payload");
    };
    assert_eq!(
        rollup.values["domain.cpu_iowait_percent"].capability,
        Capability::Unsupported
    );
    assert_eq!(rollup.values["domain.cpu_busy_percent"].mean, Some(15.0));
}

#[test]
fn fully_supported_minute_payload_fits_the_history_budget() {
    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&snapshot(10.0), 60).is_none());
    assert!(accumulator.add(&snapshot(20.0), 60).is_none());
    let mut rollup = accumulator.add(&snapshot(30.0), 120).unwrap();
    for value in rollup.values.values_mut() {
        *value = RollupValue {
            min: Some(1.0),
            mean: Some(2.0),
            max: Some(3.0),
            last: Some(4.0),
            counter_delta: Some(5.0),
            capability: Capability::Supported,
        };
    }
    // The legacy snapshot omits the xp-proxy role; a native node reports it too.
    for metric in [
        "cpu_percent",
        "rss_bytes",
        "pss_bytes",
        "read_bytes_per_second",
        "write_bytes_per_second",
        "fd_count",
        "thread_count",
    ] {
        rollup.values.insert(
            format!("xp_proxy.{metric}"),
            RollupValue {
                min: Some(1.0),
                mean: Some(2.0),
                max: Some(3.0),
                last: Some(4.0),
                counter_delta: Some(5.0),
                capability: Capability::Supported,
            },
        );
    }
    let payload = ResourceHistoryPayload::Rollup {
        resolution: "1m".to_string(),
        rollup,
    };
    let size = payload.encoded_size();
    assert!(
        size > 2 * 1024,
        "expected a fully supported payload above the old 2 KiB budget, got {size}"
    );
    assert!(
        payload.validate_budget().is_ok(),
        "fully supported payload is {size} bytes"
    );
}

#[test]
fn rollup_records_fixed_domain_fields() {
    let mut snapshot = snapshot(10.0);
    snapshot.domain.load1 = Measurement::supported(1.5);
    snapshot.domain.swap_total_bytes = Measurement::supported(4_096.0 as u64);
    snapshot.domain.swap_free_bytes = Measurement::supported(2_048.0 as u64);
    let mut accumulator = RollupAccumulator::new();
    assert!(accumulator.add(&snapshot, 60).is_none());
    let rollup = accumulator.add(&snapshot, 120).unwrap();
    assert_eq!(rollup.values["domain.load1"].last, Some(1.5));
    assert_eq!(rollup.values["domain.swap_total_bytes"].last, Some(4_096.0));
    assert_eq!(rollup.values["domain.swap_free_bytes"].last, Some(2_048.0));
}

#[test]
fn history_capacity_preflight_is_bounded_by_quota_share() {
    assert!(resource_history_capacity_preflight(10, 3 * 1024 * 1024 * 1024).is_ok());
    let error = resource_history_capacity_preflight(100, 10 * 1024 * 1024 * 1024).unwrap_err();
    assert_eq!(
        error.required_bytes,
        100 * RESOURCE_HISTORY_PER_NODE_CAPACITY_BYTES
    );
    assert_eq!(error.allowed_bytes, RESOURCE_HISTORY_MAX_QUOTA_BYTES);
}

#[test]
fn history_metric_validation_rejects_dynamic_labels() {
    assert!(validate_history_metric("cpu_busy_percent", None).is_ok());
    assert!(validate_history_metric("cpu_percent", Some(ResourceRole::Xp)).is_ok());
    assert!(validate_history_metric("pid.123.cpu", Some(ResourceRole::Xp)).is_err());
    assert!(validate_history_metric("cpu_percent", None).is_err());
}

#[tokio::test]
async fn sample_ring_is_bounded() {
    let directory = tempfile::tempdir().unwrap();
    let handle = ResourceMonitorHandle {
        inner: Arc::new(RwLock::new(ResourceState {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            reader: LinuxResourceReader::with_runtime_targets(
                directory.path().to_path_buf(),
                ManagedRuntimeTargets::default(),
            ),
            collector: CollectorState::default(),
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            current: None,
            rollup: RollupAccumulator::new(),
            recent_rollups: VecDeque::new(),
            alert_progress: HashMap::new(),
            active_alerts: Vec::new(),
            pending_gap: None,
        })),
        store: Arc::new(StdMutex::new(ResourceStore::memory())),
        state_store: None,
    };
    for _ in 0..(MAX_SAMPLES + 5) {
        handle.sample_once().await;
    }
    assert_eq!(handle.inner.read().await.samples.len(), MAX_SAMPLES);
}

#[tokio::test]
async fn recent_rollups_keep_one_extra_bucket_for_replay_overflow() {
    let directory = tempfile::tempdir().unwrap();
    let rollups = (0..RECENT_ROLLUP_CAPACITY)
        .rev()
        .map(|index| ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            bucket_start_unix_seconds: 1_765_000_020 + index as i64 * 60,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: BTreeMap::new(),
        })
        .collect::<VecDeque<_>>();
    let handle = ResourceMonitorHandle {
        inner: Arc::new(RwLock::new(ResourceState {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            reader: LinuxResourceReader::with_runtime_targets(
                directory.path().to_path_buf(),
                ManagedRuntimeTargets::default(),
            ),
            collector: CollectorState::default(),
            samples: VecDeque::with_capacity(MAX_SAMPLES),
            current: None,
            rollup: RollupAccumulator::new(),
            recent_rollups: rollups,
            alert_progress: HashMap::new(),
            active_alerts: Vec::new(),
            pending_gap: None,
        })),
        store: Arc::new(StdMutex::new(ResourceStore::memory())),
        state_store: None,
    };
    let selected = handle.recent_rollups(62).await;
    assert_eq!(selected.len(), 62);
    assert!(selected[0].bucket_start_unix_seconds < selected[61].bucket_start_unix_seconds);
}

#[test]
fn alert_policy_emits_one_open_and_one_recovery_transition() {
    let directory = tempfile::tempdir().unwrap();
    let mut state = ResourceState {
        node_id: xp_test_fixtures::primary_node_id().to_owned(),
        reader: LinuxResourceReader::with_runtime_targets(
            directory.path().to_path_buf(),
            ManagedRuntimeTargets::default(),
        ),
        collector: CollectorState::default(),
        samples: VecDeque::new(),
        current: None,
        rollup: RollupAccumulator::new(),
        recent_rollups: VecDeque::new(),
        alert_progress: HashMap::new(),
        active_alerts: Vec::new(),
        pending_gap: None,
    };
    let policy = ResourcePolicy {
        cpu_warning_minutes: 2,
        cpu_critical_minutes: 3,
        ..ResourcePolicy::default()
    };
    let mut high = RollupAccumulator::new();
    assert!(high.add(&snapshot(90.0), 60).is_none());
    assert!(high.add(&snapshot(90.0), 60).is_none());
    let high = high.add(&snapshot(90.0), 120).unwrap();
    assert!(state.evaluate_alerts(&high, &policy).is_empty());
    let opened = state.evaluate_alerts(&high, &policy);
    assert!(matches!(opened.as_slice(), [ResourceAlertAction::Open(_)]));
    assert!(state.evaluate_alerts(&high, &policy).is_empty());
    let mut low = high.clone();
    low.values.get_mut("domain.cpu_busy_percent").unwrap().last = Some(20.0);
    let recovered = state.evaluate_alerts(&low, &policy);
    assert!(matches!(
        recovered.as_slice(),
        [ResourceAlertAction::Recover(_)]
    ));
}

#[test]
fn active_alert_timestamp_advances_with_new_rollup_bucket() {
    let opened_at = xp_test_fixtures::baseline_timestamp().to_string();
    let mut alerts = vec![ResourceAlert {
        id: "node-a:node.cpu_busy_percent".to_string(),
        alert_type: "resource_threshold".to_string(),
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        scope: "node".to_string(),
        metric: "cpu_busy_percent".to_string(),
        severity: "critical".to_string(),
        opened_at: opened_at.clone(),
        latest_bucket_start_unix_seconds: 60,
    }];
    refresh_active_alert_timestamps(&mut alerts, 120);
    assert_eq!(alerts[0].latest_bucket_start_unix_seconds, 120);
    assert_eq!(alerts[0].opened_at, opened_at);
    refresh_active_alert_timestamps(&mut alerts, 90);
    assert_eq!(alerts[0].latest_bucket_start_unix_seconds, 120);
}

#[test]
fn xp_pss_budget_alerts_at_fixed_warning_and_critical_thresholds() {
    let directory = tempfile::tempdir().unwrap();
    let mut state = ResourceState {
        node_id: xp_test_fixtures::primary_node_id().to_owned(),
        reader: LinuxResourceReader::with_runtime_targets(
            directory.path().to_path_buf(),
            ManagedRuntimeTargets::default(),
        ),
        collector: CollectorState::default(),
        samples: VecDeque::new(),
        current: None,
        rollup: RollupAccumulator::new(),
        recent_rollups: VecDeque::new(),
        alert_progress: HashMap::new(),
        active_alerts: Vec::new(),
        pending_gap: None,
    };
    let mut rollup = ResourceRollup {
        node_id: xp_test_fixtures::primary_node_id().to_owned(),
        bucket_start_unix_seconds: 60,
        expected_samples: 1,
        captured_samples: 1,
        capability: Capability::Supported,
        values: BTreeMap::new(),
    };
    rollup.values.insert(
        "xp.pss_bytes".to_owned(),
        RollupValue {
            min: Some(28.0 * 1024.0 * 1024.0),
            mean: Some(28.0 * 1024.0 * 1024.0),
            max: Some(28.0 * 1024.0 * 1024.0),
            last: Some(28.0 * 1024.0 * 1024.0),
            counter_delta: None,
            capability: Capability::Supported,
        },
    );
    let policy = ResourcePolicy::default();
    let actions = state.evaluate_alerts(&rollup, &policy);
    assert!(matches!(
        actions.as_slice(),
        [ResourceAlertAction::Open(alert)]
            if alert.metric == "pss_bytes" && alert.severity == "warning"
    ));
    rollup.values.get_mut("xp.pss_bytes").unwrap().max = Some(32.0 * 1024.0 * 1024.0);
    let actions = state.evaluate_alerts(&rollup, &policy);
    assert!(matches!(
        actions.as_slice(),
        [ResourceAlertAction::Open(alert)]
            if alert.metric == "pss_bytes" && alert.severity == "critical"
    ));
    rollup.values.get_mut("xp.pss_bytes").unwrap().max = Some(20.0 * 1024.0 * 1024.0);
    let expected_alert_id = format!("{}:xp.pss_bytes", xp_test_fixtures::primary_node_id());
    assert!(matches!(
        state.evaluate_alerts(&rollup, &policy).as_slice(),
        [ResourceAlertAction::Recover(id)] if id == &expected_alert_id
    ));
}

#[test]
fn raft_policy_command_is_revisioned_and_validated() {
    let mut state = crate::state::PersistedState::empty();
    let mut policy = ResourcePolicy {
        cpu_warning_percent: 80.0,
        ..ResourcePolicy::default()
    };
    policy.node_overrides.insert(
        "node-a".to_string(),
        ResourcePolicyOverride {
            cpu_warning_percent: Some(70.0),
            ..ResourcePolicyOverride::default()
        },
    );
    policy.role_overrides.insert(
        ResourceRole::Xp,
        ResourcePolicyOverride {
            cpu_warning_percent: Some(60.0),
            ..ResourcePolicyOverride::default()
        },
    );
    policy.role_overrides.insert(
        ResourceRole::XpProxy,
        ResourcePolicyOverride {
            cpu_warning_percent: Some(55.0),
            ..ResourcePolicyOverride::default()
        },
    );
    policy.revision = 99;
    let command = crate::state::DesiredStateCommand::SetResourcePolicy {
        policy: policy.clone(),
        expected_revision: 1,
    };
    command.apply(&mut state).unwrap();
    let committed: ResourcePolicy = serde_json::from_value(
        state
            .resource_policy
            .clone()
            .expect("committed resource policy"),
    )
    .unwrap();
    assert_eq!(committed.revision, 2);
    assert_eq!(committed.cpu_warning_percent, 80.0);
    assert_eq!(committed.for_node("node-a").cpu_warning_percent, 70.0);
    assert_eq!(
        committed
            .for_role("node-a", Some(ResourceRole::Xp))
            .cpu_warning_percent,
        60.0
    );
    assert_eq!(
        committed
            .for_role("node-a", Some(ResourceRole::XpProxy))
            .cpu_warning_percent,
        55.0
    );

    let stale = crate::state::DesiredStateCommand::SetResourcePolicy {
        policy,
        expected_revision: 1,
    };
    assert!(matches!(
        stale.apply(&mut state),
        Err(crate::state::StoreError::ResourcePolicyConflict {
            current_revision: 2
        })
    ));

    let invalid = ResourcePolicy {
        cpu_warning_percent: f64::NAN,
        ..ResourcePolicy::default()
    };
    let invalid = crate::state::DesiredStateCommand::SetResourcePolicy {
        policy: invalid,
        expected_revision: 2,
    };
    assert!(matches!(
        invalid.apply(&mut state),
        Err(crate::state::StoreError::ResourcePolicyInvalid { .. })
    ));
}
