use rusqlite::{Connection, params};
use tempfile::TempDir;

use super::*;
use crate::uptime_monitor::MonitorLifecycle;

fn observation(slot: u64) -> Observation {
    Observation {
        monitor_id: "monitor".to_owned(),
        revision: 1,
        observer_node_id: "node".to_owned(),
        observer_set_node_ids: vec!["node".to_owned()],
        expected_observer_count: 1,
        slot_unix_seconds: slot,
        observed_at_unix_seconds: slot,
        outcome: ObservationOutcome::Success,
        error: None,
        latency_ms: Some(xp_test_fixtures::number_value4()),
        status_code: Some(200),
        packet_loss_percent: 0,
        ad_hoc: false,
    }
}

fn capture_gap_monitor() -> ServiceMonitor {
    ServiceMonitor {
        monitor_id: "monitor".to_owned(),
        name: "Example".to_owned(),
        target: MonitorTarget::Tcping {
            host: xp_test_fixtures::primary_host().to_owned(),
            port: 443,
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy {
            mode: crate::uptime_monitor::ObserverPolicyMode::Include,
            node_ids: vec!["node".to_owned()],
        },
        lifecycle: MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 60,
    }
}

#[tokio::test]
async fn sqlite_runtime_cache_size_is_bounded() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let runtime = handle.inner.lock().await;
    assert_eq!(
        runtime
            .connection
            .query_row("PRAGMA cache_size", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        -512
    );
}

#[test]
fn tcp_connect_timeout_never_exceeds_the_shared_total_deadline() {
    assert_eq!(
        tcp_connect_timeout(Duration::ZERO),
        Some(Duration::from_secs(u64::from(
            DEFAULT_CONNECT_TIMEOUT_SECONDS
        )))
    );
    assert_eq!(
        tcp_connect_timeout(Duration::from_secs(7)),
        Some(Duration::from_secs(3))
    );
    assert_eq!(
        tcp_connect_timeout(Duration::from_secs(u64::from(
            DEFAULT_TOTAL_TIMEOUT_SECONDS
        ))),
        None
    );
}

#[tokio::test]
async fn persists_pending_observations_before_history_delivery() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    handle.record(observation(60)).await.unwrap();
    handle.record(observation(60)).await.unwrap();
    let pending = handle.pending(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    handle
        .mark_enqueued(&[pending[0].id.clone()])
        .await
        .unwrap();
    assert!(handle.pending(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn recent_observations_keeps_the_newest_rows_in_ascending_order() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    for slot in [60, 120, 180, 240, 300] {
        handle.record(observation(slot)).await.unwrap();
    }
    let recent = handle
        .recent_observations("monitor", 0, 600, 3)
        .await
        .unwrap();
    let slots = recent
        .iter()
        .map(|observation| observation.slot_unix_seconds)
        .collect::<Vec<_>>();
    assert_eq!(slots, vec![180, 240, 300]);
    let oldest = handle.observations("monitor", 0, 600, 3).await.unwrap();
    let slots = oldest
        .iter()
        .map(|observation| observation.slot_unix_seconds)
        .collect::<Vec<_>>();
    assert_eq!(slots, vec![60, 120, 180]);
}

#[tokio::test]
async fn coalesces_skipped_slots_into_a_persisted_capture_gap() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = ServiceMonitor {
        monitor_id: "monitor".to_owned(),
        name: "Example".to_owned(),
        target: MonitorTarget::Tcping {
            host: xp_test_fixtures::primary_host().to_owned(),
            port: 443,
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy {
            mode: crate::uptime_monitor::ObserverPolicyMode::Include,
            node_ids: vec!["node".to_owned()],
        },
        lifecycle: MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 60,
    };

    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
            .await
            .unwrap()
    );
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 120)
            .await
            .unwrap()
    );
    let pending = handle.pending_capture_gaps(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].range.start_slot_unix_seconds, 60);
    assert_eq!(pending[0].range.end_slot_unix_seconds, 120);

    let claimed = handle.claim_pending_capture_gaps(10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    handle
        .mark_capture_gaps_enqueued(&[claimed[0].id.clone()])
        .await
        .unwrap();
    assert!(handle.pending_capture_gaps(10).await.unwrap().is_empty());
    assert_eq!(
        handle
            .capture_gaps("monitor", 0, 180, 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn coalesces_a_delayed_gap_into_both_adjacent_ranges() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = ServiceMonitor {
        monitor_id: "monitor".to_owned(),
        name: "Example".to_owned(),
        target: MonitorTarget::Tcping {
            host: xp_test_fixtures::primary_host().to_owned(),
            port: 443,
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy {
            mode: crate::uptime_monitor::ObserverPolicyMode::Include,
            node_ids: vec!["node".to_owned()],
        },
        lifecycle: MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 60,
    };
    for slot in [60, 180] {
        assert!(
            handle
                .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], slot)
                .await
                .unwrap()
        );
    }
    assert_eq!(handle.pending_capture_gaps(10).await.unwrap().len(), 2);
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 120)
            .await
            .unwrap()
    );
    let pending = handle.pending_capture_gaps(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].range.start_slot_unix_seconds, 60);
    assert_eq!(pending[0].range.end_slot_unix_seconds, 180);
}

#[tokio::test]
async fn claimed_capture_gaps_stay_frozen_for_the_delivery_batch() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = capture_gap_monitor();
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
            .await
            .unwrap()
    );
    let claimed = handle.claim_pending_capture_gaps(10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].range.start_slot_unix_seconds, 60);
    assert_eq!(claimed[0].range.end_slot_unix_seconds, 60);

    // A delayed adjacent gap must neither extend nor delete the claimed row.
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 120)
            .await
            .unwrap()
    );
    // A repeated report for a slot already covered by the claimed range is a no-op.
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
            .await
            .unwrap()
    );
    let pending = handle.pending_capture_gaps(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].range.start_slot_unix_seconds, 120);
    assert_eq!(pending[0].range.end_slot_unix_seconds, 120);
    let claimed_range = handle
        .capture_gaps("monitor", 0, 240, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|gap| gap.id == claimed[0].id)
        .map(|gap| {
            (
                gap.range.start_slot_unix_seconds,
                gap.range.end_slot_unix_seconds,
            )
        });
    assert_eq!(claimed_range, Some((60, 60)));

    handle
        .mark_capture_gaps_enqueued(&[claimed[0].id.clone()])
        .await
        .unwrap();
    let pending = handle.pending_capture_gaps(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].range.start_slot_unix_seconds, 120);
}

#[tokio::test]
async fn released_capture_gaps_return_to_pending_for_the_next_batch() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = capture_gap_monitor();
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
            .await
            .unwrap()
    );
    let claimed = handle.claim_pending_capture_gaps(10).await.unwrap();
    handle
        .release_capture_gaps(&[claimed[0].id.clone()])
        .await
        .unwrap();
    // The released row is pending again and coalesces with the delayed adjacent slot.
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 120)
            .await
            .unwrap()
    );
    let pending = handle.pending_capture_gaps(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].range.start_slot_unix_seconds, 60);
    assert_eq!(pending[0].range.end_slot_unix_seconds, 120);
}

#[tokio::test]
async fn a_restart_returns_claimed_capture_gaps_to_pending() {
    let temporary = TempDir::new().unwrap();
    {
        let handle = UptimeHandle::load(temporary.path()).unwrap();
        let monitor = capture_gap_monitor();
        assert!(
            handle
                .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
                .await
                .unwrap()
        );
        assert_eq!(
            handle.claim_pending_capture_gaps(10).await.unwrap().len(),
            1
        );
        assert!(handle.pending_capture_gaps(10).await.unwrap().is_empty());
    }
    let reopened = UptimeHandle::load(temporary.path()).unwrap();
    let pending = reopened.pending_capture_gaps(10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].range.start_slot_unix_seconds, 60);
}

#[tokio::test]
async fn suspends_capture_when_the_gap_backlog_reaches_its_high_watermark() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    {
        let runtime = handle.inner.lock().await;
        let transaction = runtime.connection.unchecked_transaction().unwrap();
        for index in 0..(MAX_PENDING_CAPTURE_GAPS * HIGH_WATERMARK_PERCENT / 100) {
            transaction
                .execute(
                    "INSERT INTO uptime_capture_gaps
                     (id, monitor_id, revision, observer_node_id, interval_seconds,
                      observer_set_node_ids_json, start_slot_unix_seconds, end_slot_unix_seconds)
                     VALUES (?1, ?2, 1, 'node', 60, ?3, 60, 60)",
                    params![
                        format!("gap-{index}"),
                        format!("monitor-{index}"),
                        br#"["node"]"#,
                    ],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
    }

    assert!(handle.capture_state().await.unwrap().suspended);
    let monitor = ServiceMonitor {
        monitor_id: "monitor".to_owned(),
        name: "Example".to_owned(),
        target: MonitorTarget::Tcping {
            host: xp_test_fixtures::primary_host().to_owned(),
            port: 443,
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy {
            mode: crate::uptime_monitor::ObserverPolicyMode::Include,
            node_ids: vec!["node".to_owned()],
        },
        lifecycle: MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 60,
    };
    assert!(
        !handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
            .await
            .unwrap()
    );
    let pending = handle
        .claim_pending_capture_gaps(
            usize::try_from(
                MAX_PENDING_CAPTURE_GAPS * (HIGH_WATERMARK_PERCENT - LOW_WATERMARK_PERCENT) / 100,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    handle
        .mark_capture_gaps_enqueued(&pending.iter().map(|gap| gap.id.clone()).collect::<Vec<_>>())
        .await
        .unwrap();
    assert!(!handle.capture_state().await.unwrap().suspended);
    assert!(
        handle
            .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], 60)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn ad_hoc_run_persists_its_terminal_observation() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let run = AdHocRun {
        run_id: xp_test_fixtures::primary_probe_run_id().to_owned(),
        monitor_id: "monitor".to_owned(),
        state: AdHocRunState::Queued,
        created_at_unix_seconds: 60,
        completed_at_unix_seconds: None,
        observation: None,
        reason: None,
    };
    handle.create_ad_hoc_run(&run).await.unwrap();
    handle.mark_ad_hoc_run_running(&run.run_id).await.unwrap();
    let mut result = observation(61);
    result.ad_hoc = true;
    assert!(
        handle
            .record_with_id(run.run_id.clone(), result.clone())
            .await
            .unwrap()
    );
    handle
        .complete_ad_hoc_run(&run.run_id, &result)
        .await
        .unwrap();

    let saved = handle.ad_hoc_run(&run.run_id).await.unwrap().unwrap();
    assert!(matches!(saved.state, AdHocRunState::Succeeded));
    assert_eq!(saved.observation, Some(result));
}

#[tokio::test]
async fn keeps_distinct_ad_hoc_runs_from_the_same_second() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let mut first = observation(60);
    first.ad_hoc = true;
    let second = first.clone();

    assert!(
        handle
            .record_with_id("first-run".to_owned(), first)
            .await
            .unwrap()
    );
    assert!(
        handle
            .record_with_id("second-run".to_owned(), second)
            .await
            .unwrap()
    );
    assert_eq!(
        handle
            .observations("monitor", 0, 120, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn migrates_legacy_slot_key_without_dropping_ad_hoc_observations() {
    let temporary = TempDir::new().unwrap();
    let path = temporary.path().join("uptime.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "
			CREATE TABLE uptime_observations (
				id TEXT PRIMARY KEY,
				monitor_id TEXT NOT NULL,
				revision INTEGER NOT NULL,
				observer_node_id TEXT NOT NULL,
				slot_unix_seconds INTEGER NOT NULL,
				observed_at_unix_seconds INTEGER NOT NULL,
				ad_hoc INTEGER NOT NULL,
				enqueued INTEGER NOT NULL DEFAULT 0,
				payload BLOB NOT NULL,
				UNIQUE (monitor_id, revision, observer_node_id, slot_unix_seconds, ad_hoc)
			);
			",
        )
        .unwrap();
    drop(connection);

    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let mut first = observation(60);
    first.ad_hoc = true;
    let second = first.clone();
    assert!(
        handle
            .record_with_id("first-run".to_owned(), first)
            .await
            .unwrap()
    );
    assert!(
        handle
            .record_with_id("second-run".to_owned(), second)
            .await
            .unwrap()
    );
    assert_eq!(
        handle
            .observations("monitor", 0, 120, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn applies_ad_hoc_limit_per_token_fingerprint() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    for _ in 0..AD_HOC_RUNS_PER_MINUTE {
        drop(handle.acquire_ad_hoc(60, "token-a").await.unwrap());
    }
    assert!(handle.acquire_ad_hoc(60, "token-a").await.is_none());
    assert!(handle.acquire_ad_hoc(60, "token-b").await.is_some());
}

#[tokio::test]
async fn draft_cluster_test_is_isolated_from_observation_capture_and_expires() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let run = DraftClusterTest {
        run_id: xp_test_fixtures::primary_probe_run_id().to_owned(),
        target: MonitorTarget::Ping {
            host: xp_test_fixtures::primary_host().to_owned(),
        },
        observer_policy: crate::uptime_monitor::ObserverPolicy::default(),
        observer_node_ids: vec![xp_test_fixtures::primary_node_id().to_owned()],
        coordinator_node_id: xp_test_fixtures::secondary_node_id().to_owned(),
        state: DraftClusterTestState::Queued,
        created_at_unix_seconds: 100,
        expires_at_unix_seconds: 200,
        observers: vec![DraftClusterTestObserver {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            state: DraftClusterTestState::Queued,
            latency_ms: None,
            status_code: None,
            error: None,
            started_at_unix_seconds: None,
            completed_at_unix_seconds: None,
        }],
        reason: None,
    };
    handle.create_draft_test(&run).await.unwrap();
    handle
        .update_draft_test_observer(
            xp_test_fixtures::primary_probe_run_id(),
            DraftClusterTestObserverUpdate {
                node_id: xp_test_fixtures::primary_node_id().to_owned(),
                state: DraftClusterTestState::Succeeded,
                latency_ms: Some(xp_test_fixtures::number_value42()),
                status_code: Some(200),
                error: None,
                observed_at_unix_seconds: 120,
            },
        )
        .await
        .unwrap();
    let completed = handle
        .draft_test(xp_test_fixtures::primary_probe_run_id(), 120)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(completed.state, DraftClusterTestState::Succeeded));
    assert!(
        handle
            .observations(xp_test_fixtures::primary_probe_run_id(), 0, 300, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let expired = handle
        .draft_test(xp_test_fixtures::primary_probe_run_id(), 200)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(expired.state, DraftClusterTestState::Interrupted));
}

#[tokio::test]
async fn draft_cluster_test_idempotency_reuses_matching_snapshot_and_rejects_conflicts() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let run = DraftClusterTest {
        run_id: xp_test_fixtures::primary_probe_run_id().to_owned(),
        target: MonitorTarget::Ping {
            host: xp_test_fixtures::primary_host().to_owned(),
        },
        observer_policy: crate::uptime_monitor::ObserverPolicy::default(),
        observer_node_ids: vec![],
        coordinator_node_id: xp_test_fixtures::primary_node_id().to_owned(),
        state: DraftClusterTestState::Queued,
        created_at_unix_seconds: 100,
        expires_at_unix_seconds: 1_000,
        observers: vec![],
        reason: None,
    };
    let first = handle
        .create_draft_test_idempotent(&run, "caller", Some("key"), "snapshot-a", 100)
        .await
        .unwrap();
    assert!(matches!(first, DraftTestCreateOutcome::Created(_)));

    let mut retry = run.clone();
    retry.run_id = "draft-idempotent-2".to_owned();
    let existing = handle
        .create_draft_test_idempotent(&retry, "caller", Some("key"), "snapshot-a", 101)
        .await
        .unwrap();
    assert!(matches!(
        existing,
        DraftTestCreateOutcome::Existing(run)
            if run.run_id == xp_test_fixtures::primary_probe_run_id()
    ));

    let conflict = handle
        .create_draft_test_idempotent(&retry, "caller", Some("key"), "snapshot-b", 101)
        .await
        .unwrap();
    assert!(matches!(
        conflict,
        DraftTestCreateOutcome::IdempotencyConflict
    ));
}

#[test]
fn scheduled_monitor_requires_exact_slot_and_active_lifecycle() {
    let monitor = ServiceMonitor {
        monitor_id: "monitor".to_owned(),
        name: "Example".to_owned(),
        target: MonitorTarget::Tcping {
            host: xp_test_fixtures::primary_host().to_owned(),
            port: 443,
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy {
            mode: crate::uptime_monitor::ObserverPolicyMode::Include,
            node_ids: vec!["node".to_owned()],
        },
        lifecycle: MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 60,
    };
    assert!(scheduler::is_scheduled_on_local_node(&monitor, "node", 120));
    assert!(!scheduler::is_scheduled_on_local_node(
        &monitor, "node", 121
    ));
    assert!(!scheduler::is_scheduled_on_local_node(
        &monitor, "other", 120
    ));
}

#[tokio::test]
async fn http_client_tries_every_resolved_address_not_only_the_last() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn serve_once() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await;
            let _ = stream.shutdown().await;
        });
        live
    }

    // The unreachable address is last on purpose: overriding one address per `resolve` call kept
    // only the last override, so the live address must be tried first by the connector.
    let live = serve_once().await;
    let dead = SocketAddr::from(([127, 0, 0, 2], live.port()));
    let client =
        http_client::build_http_client("monitor.invalid", &[live, dead], Duration::from_secs(5))
            .unwrap();
    let response = client
        .get(format!("http://monitor.invalid:{}/", live.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);

    // The live address is last here: the connector must fall back to it after the dead one fails.
    let live = serve_once().await;
    let dead = SocketAddr::from(([127, 0, 0, 2], live.port()));
    let client =
        http_client::build_http_client("monitor.invalid", &[dead, live], Duration::from_secs(5))
            .unwrap();
    let response = client
        .get(format!("http://monitor.invalid:{}/", live.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
}

#[test]
fn slot_remaining_millis_ends_at_the_utc_slot_boundary() {
    assert_eq!(scheduler::slot_remaining_millis(60_250, 120), 59_750);
    assert_eq!(scheduler::slot_remaining_millis(60_999, 120), 59_001);
    assert_eq!(scheduler::slot_remaining_millis(120_001, 120), 0);
}

#[test]
fn slot_contains_rejects_times_before_and_after_the_slot() {
    assert!(!scheduler::slot_contains(60, 120, 59));
    assert!(scheduler::slot_contains(60, 120, 60));
    assert!(scheduler::slot_contains(60, 120, 119));
    assert!(!scheduler::slot_contains(60, 120, 120));
}

#[test]
fn a_clock_before_the_slot_is_distinguished_from_a_missed_slot() {
    assert_eq!(
        scheduler::classify_slot_instant(60, 120, 59),
        scheduler::SlotCheck::ClockBeforeSlot
    );
    assert_eq!(
        scheduler::classify_slot_instant(60, 120, 60),
        scheduler::SlotCheck::InSlot
    );
    assert_eq!(
        scheduler::classify_slot_instant(60, 120, 119),
        scheduler::SlotCheck::InSlot
    );
    assert_eq!(
        scheduler::classify_slot_instant(60, 120, 120),
        scheduler::SlotCheck::SlotMissed
    );
}

#[tokio::test]
async fn a_slot_that_closed_before_the_check_records_a_capture_gap() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = capture_gap_monitor();
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
    let slot = now.saturating_sub(now % 60).saturating_sub(120);
    let permits = Arc::new(Semaphore::new(1));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    scheduler::run_due_monitor(
        handle.clone(),
        monitor,
        "node".to_owned(),
        vec!["node".to_owned()],
        slot,
        deadline,
        permits.clone(),
    )
    .await;
    let gaps = handle
        .capture_gaps("monitor", 0, slot + 180, 10)
        .await
        .unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].range.start_slot_unix_seconds, slot);
    assert_eq!(gaps[0].range.end_slot_unix_seconds, slot);
    assert!(
        handle
            .observations("monitor", slot, slot + 60, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(permits.available_permits(), 1);
}

#[tokio::test]
async fn a_wall_clock_before_the_slot_waits_for_the_slot_instead_of_recording_a_gap() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let mut monitor = capture_gap_monitor();
    monitor.target = MonitorTarget::Tcping {
        host: xp_test_fixtures::loopback_address().to_owned(),
        port: 1,
    };
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
    let slot = now + 2;
    let permits = Arc::new(Semaphore::new(1));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    scheduler::run_due_monitor(
        handle.clone(),
        monitor,
        "node".to_owned(),
        vec!["node".to_owned()],
        slot,
        deadline,
        permits.clone(),
    )
    .await;
    let observations = handle
        .observations("monitor", slot, slot + 60, 10)
        .await
        .unwrap();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].slot_unix_seconds, slot);
    assert!(observations[0].observed_at_unix_seconds >= slot);
    assert!(
        handle
            .capture_gaps("monitor", slot, slot + 60, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(permits.available_permits(), 1);
}

#[tokio::test]
async fn an_expired_retry_cap_abandons_a_slot_before_its_wall_clock_start_without_a_gap() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = capture_gap_monitor();
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
    let slot = now + 3600;
    let permits = Arc::new(Semaphore::new(1));
    let deadline = tokio::time::Instant::now() - Duration::from_secs(61);
    scheduler::run_due_monitor(
        handle.clone(),
        monitor,
        "node".to_owned(),
        vec!["node".to_owned()],
        slot,
        deadline,
        permits.clone(),
    )
    .await;
    assert!(
        handle
            .observations("monitor", slot, slot + 60, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        handle
            .capture_gaps("monitor", slot, slot + 60, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(permits.available_permits(), 1);
}

#[tokio::test]
async fn a_capture_gap_is_not_recorded_for_a_slot_that_already_has_an_observation() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = capture_gap_monitor();
    let slot = 60;
    handle.record(observation(slot)).await.unwrap();
    assert!(handle.slot_handled("monitor", "node", slot).await.unwrap());
    assert!(
        !handle
            .slot_handled("monitor", "node", slot + 60)
            .await
            .unwrap()
    );
    handle
        .record_capture_gap(&monitor, "node".to_owned(), vec!["node".to_owned()], slot)
        .await
        .unwrap();
    assert!(
        handle
            .capture_gaps("monitor", slot, slot + 60, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let recorded = handle
        .record_capture_gap(
            &monitor,
            "node".to_owned(),
            vec!["node".to_owned()],
            slot + 60,
        )
        .await
        .unwrap();
    assert!(recorded);
    assert!(
        handle
            .slot_handled("monitor", "node", slot + 60)
            .await
            .unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn slot_deadline_anchors_to_the_captured_tick_instant() {
    let tick_instant = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        scheduler::slot_deadline(tick_instant, 60_250, 60, 60),
        tick_instant + Duration::from_millis(59_750)
    );
}

#[tokio::test(start_paused = true)]
async fn expired_slot_deadline_does_not_hand_out_a_free_permit() {
    let permits = Arc::new(Semaphore::new(1));
    let deadline = tokio::time::Instant::now();
    assert!(
        scheduler::acquire_slot_permit(&permits, deadline)
            .await
            .is_none()
    );
    assert_eq!(permits.available_permits(), 1);
}

#[tokio::test(start_paused = true)]
async fn scheduled_permit_wait_is_bounded_by_the_slot_boundary() {
    let permits = Arc::new(Semaphore::new(1));
    let held = permits.clone().acquire_owned().await.unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(held);
    });
    let started = tokio::time::Instant::now();
    let slot_deadline = started + Duration::from_secs(60);
    assert!(
        scheduler::acquire_slot_permit(&permits, slot_deadline)
            .await
            .is_some()
    );
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    release.await.unwrap();

    let held = permits.clone().acquire_owned().await.unwrap();
    let started = tokio::time::Instant::now();
    let slot_deadline = started + Duration::from_secs(60);
    assert!(
        scheduler::acquire_slot_permit(&permits, slot_deadline)
            .await
            .is_none()
    );
    assert_eq!(started.elapsed(), Duration::from_secs(60));
    drop(held);
}

#[tokio::test(start_paused = true)]
async fn scheduled_permit_exhaustion_records_a_capture_gap_at_the_slot_boundary() {
    let temporary = TempDir::new().unwrap();
    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let monitor = ServiceMonitor {
        monitor_id: "monitor".to_owned(),
        name: "Example".to_owned(),
        target: MonitorTarget::Tcping {
            host: xp_test_fixtures::primary_host().to_owned(),
            port: 443,
        },
        interval_seconds: 60,
        observer_policy: crate::uptime_monitor::ObserverPolicy {
            mode: crate::uptime_monitor::ObserverPolicyMode::Include,
            node_ids: vec!["node".to_owned()],
        },
        lifecycle: MonitorLifecycle::Active,
        revision: 1,
        revision_effective_at_unix_seconds: 60,
    };
    let permits = Arc::new(Semaphore::new(0));
    let started = tokio::time::Instant::now();
    scheduler::run_due_monitor(
        handle.clone(),
        monitor,
        "node".to_owned(),
        vec!["node".to_owned()],
        60,
        started + Duration::from_secs(60),
        permits,
    )
    .await;
    assert_eq!(started.elapsed(), Duration::from_secs(60));
    let gaps = handle.capture_gaps("monitor", 0, 180, 10).await.unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].range.start_slot_unix_seconds, 60);
    assert_eq!(gaps[0].range.end_slot_unix_seconds, 60);
}

#[cfg(target_os = "linux")]
#[test]
fn validates_icmp_echo_reply_sequence() {
    assert!(is_icmp_echo_reply(&[0, 0, 0, 0, 0, 0, 0, 2], 2));
    assert!(!is_icmp_echo_reply(&[0, 0, 0, 0, 0, 0, 0, 3], 2));
    assert!(!is_icmp_echo_reply(&[8, 0, 0, 0, 0, 0, 0, 2], 2));
}
