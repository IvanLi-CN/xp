use super::*;

#[test]
fn ready_local_standby_drains_durable_backlog_and_retries_remote_primary() {
    let directory = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(directory.path());
    let mut runtime = RepositoryReplicaRuntime::load(storage.clone()).unwrap();
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("local".to_owned()).unwrap(),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).unwrap(),
        X25519PublicKey::from_bytes([12; 32]).unwrap(),
    )
    .unwrap();
    for sequence in 0..3_u64 {
        runtime
            .queue_local_source_segment(
                "cluster-a",
                identity.clone(),
                &signing_key,
                vec![SyncRecord::new(
                    "local",
                    "local",
                    "runtime.v1",
                    1,
                    sequence.to_be_bytes().to_vec(),
                    b"sample".to_vec(),
                    false,
                )],
                100 + sequence,
            )
            .unwrap();
    }
    for _ in 0..3 {
        runtime
            .record_local_source_collector_delivery("remote", "remote", false)
            .unwrap();
    }
    drop(runtime);
    let mut runtime = RepositoryReplicaRuntime::load(storage.clone()).unwrap();
    for now in 200..203 {
        let selected = super::super::source_delivery::avoid_local_source_fallback(
            runtime.local_source_collector("remote", Some("local")),
            "remote",
            "local",
            true,
        );
        assert_eq!(selected, "local", "a Ready standby must remain eligible");
        let page = runtime.local_source_pending_segments_page_with_budget(1, 1024 * 1024);
        assert_eq!(page.len(), 1);
        runtime
            .receive_wire("cluster-a", &identity, &page[0].wire, now)
            .unwrap();
        // A lost ACK can replay the same wire through the strict receiver without adding rows.
        runtime
            .receive_wire("cluster-a", &identity, &page[0].wire, now)
            .unwrap();
        runtime
            .acknowledge_local_source_segments_via_without_hydrating(&page, now, "local")
            .unwrap();
        runtime
            .record_local_source_collector_delivery("remote", &selected, true)
            .unwrap();
        drop(runtime);
        runtime = RepositoryReplicaRuntime::load(storage.clone()).unwrap();
        assert_eq!(
            storage
                .source_delivery_journal_summary()
                .unwrap()
                .pending_segments,
            usize::try_from(202 - now).unwrap()
        );
    }
    assert_eq!(
        runtime.local_source_collector("remote", Some("local")),
        "remote"
    );
    assert_eq!(
        storage
            .source_delivery_journal_summary()
            .unwrap()
            .last_acknowledged_at,
        Some(202)
    );
    assert_eq!(
        serde_json::to_value(runtime.runtime_status(203).unwrap()).unwrap()["record_count"],
        3
    );
}

#[test]
fn failed_local_standby_retries_remote_primary_without_acknowledging_backlog() {
    let directory = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(directory.path());
    let mut runtime = RepositoryReplicaRuntime::load(storage.clone()).unwrap();
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("local".to_owned()).unwrap(),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).unwrap(),
        X25519PublicKey::from_bytes([12; 32]).unwrap(),
    )
    .unwrap();
    let first = runtime
        .queue_local_source_segment(
            "cluster-a",
            identity.clone(),
            &signing_key,
            vec![SyncRecord::new(
                "local",
                "local",
                "runtime.v1",
                1,
                b"first".to_vec(),
                b"original".to_vec(),
                false,
            )],
            100,
        )
        .unwrap()
        .unwrap();
    runtime
        .acknowledge_local_source_segment_via(&first.wire, 101, "direct")
        .unwrap();
    let signed_first = crate::history_sync::SignedSegment::from_wire(&first.wire).unwrap();
    let alternate = CanonicalSegment::new(
        "cluster-a",
        signed_first.canonical().first_cursor().clone(),
        vec![SyncRecord::new(
            "local",
            "local",
            "runtime.v1",
            1,
            b"first".to_vec(),
            b"different retained head".to_vec(),
            false,
        )],
        None,
        100,
        100,
    )
    .unwrap()
    .sign(&signing_key)
    .unwrap()
    .wire_bytes()
    .unwrap();
    runtime
        .receive_wire("cluster-a", &identity, &alternate, 102)
        .unwrap();
    let pending = runtime
        .queue_local_source_segment(
            "cluster-a",
            identity.clone(),
            &signing_key,
            vec![SyncRecord::new(
                "local",
                "local",
                "runtime.v1",
                1,
                b"next".to_vec(),
                b"sample".to_vec(),
                false,
            )],
            103,
        )
        .unwrap()
        .unwrap();
    for _ in 0..3 {
        runtime
            .record_local_source_collector_delivery("remote", "remote", false)
            .unwrap();
    }
    assert_eq!(
        runtime.local_source_collector("remote", Some("local")),
        "local"
    );
    assert!(matches!(
        runtime.receive_wire("cluster-a", &identity, &pending.wire, 104),
        Err(
            crate::state::history_repository::replica::RepositoryRuntimeError::Protocol(
                crate::history_sync::ProtocolError::HashChainMismatch
            )
        )
    ));
    runtime
        .record_local_source_collector_delivery("remote", "local", false)
        .unwrap();
    drop(runtime);
    let runtime = RepositoryReplicaRuntime::load(storage.clone()).unwrap();
    assert_eq!(
        runtime.local_source_collector("remote", Some("local")),
        "remote"
    );
    let journal = storage.source_delivery_journal_summary().unwrap();
    assert_eq!(journal.pending_segments, 1);
    assert_eq!(journal.last_acknowledged_at, Some(101));
    assert_eq!(
        runtime.local_source_pending_segments()[0].wire,
        pending.wire
    );
}

#[tokio::test]
async fn rejected_stream_does_not_pin_other_streams_or_acknowledge_its_gap() {
    rejected_stream_case(false, false, Duration::ZERO).await;
}

#[tokio::test]
async fn rejected_tombstone_blocks_live_stream_recovery() {
    rejected_stream_case(true, false, Duration::ZERO).await;
}

#[tokio::test]
async fn rejected_gap_evidence_is_not_acknowledged_by_an_independent_stream() {
    rejected_stream_case(false, true, Duration::ZERO).await;
}

#[tokio::test(start_paused = true)]
async fn independent_stream_accepts_a_real_ack_after_fifteen_seconds() {
    rejected_stream_case(false, false, Duration::from_secs(16)).await;
}

#[tokio::test(start_paused = true)]
async fn independent_stream_deadline_preserves_unacknowledged_wires() {
    let start = tokio::time::Instant::now();
    rejected_stream_case(
        false,
        false,
        REPOSITORY_REQUEST_BUDGET + Duration::from_secs(1),
    )
    .await;
    assert!(start.elapsed() <= REPOSITORY_REQUEST_BUDGET);
}

async fn rejected_stream_case(tombstone: bool, with_gaps: bool, delay: Duration) {
    use crate::state::history_repository::replica::RepositoryReplicaSegment;
    let source_dir = tempfile::tempdir().unwrap();
    let collector_dir = tempfile::tempdir().unwrap();
    let source_storage = HistoryStorage::open(source_dir.path());
    let mut source = RepositoryReplicaRuntime::load(source_storage.clone()).unwrap();
    let mut collector =
        RepositoryReplicaRuntime::load(HistoryStorage::open(collector_dir.path())).unwrap();
    let key = SigningKey::from_bytes(&[11; 32]);
    let identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("local".to_owned()).unwrap(),
        Ed25519PublicKey::from_bytes(key.verifying_key().to_bytes()).unwrap(),
        X25519PublicKey::from_bytes([12; 32]).unwrap(),
    )
    .unwrap();
    let mut queued = Vec::new();
    for (schema, sequence) in [("runtime.v1", 0), ("runtime.v1", 1), ("connections.v1", 0)] {
        queued.push(
            source
                .queue_local_source_segment(
                    "cluster-a",
                    identity.clone(),
                    &key,
                    vec![SyncRecord::new(
                        "local",
                        "local",
                        schema,
                        1,
                        sequence.to_string().into_bytes(),
                        b"sample".to_vec(),
                        tombstone && schema == "runtime.v1",
                    )],
                    100 + sequence,
                )
                .unwrap()
                .unwrap(),
        );
    }
    // The predecessor was acknowledged before this collector lost its original prefix.
    source
        .acknowledge_local_source_segment_via(&queued[0].wire, 110, "direct")
        .unwrap();
    let page = source.local_source_pending_segments();
    assert_eq!(page.len(), 2);
    let missing_wire = page
        .iter()
        .find(|segment| {
            SignedSegment::from_wire(&segment.wire)
                .unwrap()
                .canonical()
                .first_cursor()
                .sequence()
                == 1
        })
        .unwrap()
        .wire
        .clone();
    let gaps = if with_gaps {
        vec![
            crate::state::history_repository::replica::RepositoryReplicaGap {
                source_node_id: "local".to_owned(),
                source_epoch: 1,
                stream: "runtime".to_owned(),
                first_sequence: 0,
                last_sequence: 0,
                start_unix_seconds: 100,
                end_unix_seconds: 100,
                permanent: false,
                reason: Some("source_backpressure".to_owned()),
            },
        ]
    } else {
        vec![]
    };
    let mut requests_sent = 0;
    let delivered = super::super::source_delivery::deliver_with_transport(
        "collector",
        &page,
        &gaps,
        |requests, _| {
            requests_sent += 1;
            let segments = requests
                .iter()
                .map(|request| RepositoryReplicaSegment {
                    identity: request.identity.clone(),
                    wire: request.decode_wire().unwrap(),
                })
                .collect::<Vec<_>>();
            let result = collector
                .receive_wire_batch_from_repository_with_gaps(
                    "cluster-a",
                    &segments,
                    &requests[0].gaps,
                    120,
                    &["collector".to_owned()],
                    "collector",
                )
                .map_err(|error| {
                    RepositoryDirectError::SequenceRejected(anyhow::anyhow!(
                        "repository peer rejected request with 400 Bad Request: {error}"
                    ))
                });
            let recovery = requests_sent > 1;
            async move {
                if recovery {
                    tokio::time::sleep(delay).await;
                }
                result
            }
        },
    )
    .await
    .unwrap();
    assert!(!delivered.delivery_succeeded);
    let confirmed = !tombstone && !with_gaps && delay < REPOSITORY_REQUEST_BUDGET;
    assert_eq!(
        delivered.delivered_segments.len(),
        usize::from(confirmed),
        "a missing runtime prefix must not pin valid connection history"
    );
    if with_gaps {
        assert_eq!(requests_sent, 1, "failed gap evidence is an ACK barrier");
    }
    source
        .acknowledge_local_source_segments_via_without_hydrating(
            &delivered.delivered_segments,
            121,
            "direct",
        )
        .unwrap();
    drop(source);
    let source = RepositoryReplicaRuntime::load(source_storage.clone()).unwrap();
    let pending = source.local_source_pending_segments();
    assert_eq!(pending.len(), if confirmed { 1 } else { 2 });
    assert!(
        pending.iter().any(|segment| segment.wire == missing_wire),
        "unacknowledged original wire survives restart"
    );
    assert_eq!(
        source_storage
            .source_delivery_journal_summary()
            .unwrap()
            .pending_segments,
        pending.len()
    );
}

#[tokio::test]
async fn refresh_uptime_journal_pause_checks_capacity_quarantine_errors_and_lock_contention() {
    let directory = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(directory.path());
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).unwrap(),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).unwrap(),
        X25519PublicKey::from_bytes([12; 32]).unwrap(),
    )
    .unwrap();
    let mut runtime = RepositoryReplicaRuntime::load(storage).unwrap();
    runtime
        .queue_local_source_segment(
            "cluster-a",
            identity.clone(),
            &signing_key,
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                b"runtime:0".to_vec(),
                b"sample".to_vec(),
                false,
            )],
            100,
        )
        .unwrap();
    let replica = std::sync::Arc::new(tokio::sync::Mutex::new(runtime));
    let uptime_dir = tempfile::tempdir().unwrap();
    let uptime = crate::uptime_runtime::UptimeHandle::load(uptime_dir.path()).unwrap();

    // Startup initialization clears the initial fail-closed state once the lock is verified.
    uptime.set_journal_capture_paused(true);
    super::super::source::initialize_uptime_journal_capture_paused(
        std::sync::Arc::clone(&replica),
        uptime.clone(),
    )
    .await;
    assert!(!uptime.capture_state().await.unwrap().suspended);

    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(!uptime.capture_state().await.unwrap().suspended);

    // Mark the journal capacity-suspended; refresh must pause uptime capture.
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET capacity_suspended = 1 WHERE singleton = 1",
                [],
            )
            .unwrap();
    }
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(uptime.capture_state().await.unwrap().suspended);

    // Held replica lock returns promptly without overwriting the cached pause state.
    {
        let _held = replica.lock().await;
        tokio::time::timeout(
            Duration::from_secs(2),
            refresh_uptime_journal_capture_paused(&replica, &uptime),
        )
        .await
        .expect("refresh must not block on held replica lock");
        assert!(uptime.journal_capture_paused());
        uptime.set_journal_capture_paused(false);
        tokio::time::timeout(
            Duration::from_secs(2),
            refresh_uptime_journal_capture_paused(&replica, &uptime),
        )
        .await
        .expect("refresh must not block on held replica lock");
        assert!(!uptime.journal_capture_paused());
    }

    // Clear capacity suspension; unrelated stream quarantine must not pause uptime.
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET capacity_suspended = 0 WHERE singleton = 1",
                [],
            )
            .unwrap();
    }
    assert!(
        replica
            .lock()
            .await
            .record_local_source_stream_quarantine(&crate::history_sync::StreamQuarantine {
                source_node_id: "node-a".to_owned(),
                stream: "runtime".to_owned(),
                quarantined_epoch: 1,
                receiver_watermark: 0,
                next_epoch: 2,
            })
            .unwrap()
    );
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(!uptime.capture_state().await.unwrap().suspended);

    // An unrelated quarantined stream that fills the physical hard cap still pauses capture.
    let max_segments = crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS;
    let max_bytes = crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_BYTES;
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET pending_segments = ?1, pending_bytes = 1, capacity_suspended = 0
                 WHERE singleton = 1",
                rusqlite::params![max_segments as i64],
            )
            .unwrap();
    }
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(uptime.capture_state().await.unwrap().suspended);
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET pending_segments = 1, pending_bytes = ?1, capacity_suspended = 0
                 WHERE singleton = 1",
                rusqlite::params![max_bytes as i64],
            )
            .unwrap();
    }
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(uptime.capture_state().await.unwrap().suspended);

    // Sub-cap byte rejection latches pause so refresh does not flap back to unpaused.
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET pending_segments = 1, pending_bytes = ?1, capacity_suspended = 0
                 WHERE singleton = 1",
                rusqlite::params![(max_bytes - 1) as i64],
            )
            .unwrap();
    }
    let byte_error = replica
        .lock()
        .await
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            identity.clone(),
            &signing_key,
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "traffic.v1",
                1,
                b"traffic:0".to_vec(),
                b"sample".to_vec(),
                false,
            )],
            101,
            &[],
        )
        .unwrap_err();
    assert!(
        byte_error
            .to_string()
            .contains("source delivery journal capacity guard")
    );
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(uptime.capture_state().await.unwrap().suspended);
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET pending_bytes = 1, capacity_suspended = 0 WHERE singleton = 1",
                [],
            )
            .unwrap();
    }
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(!uptime.capture_state().await.unwrap().suspended);

    // Sub-cap multi-segment rejection latches pause until total usage drops below it.
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET pending_segments = ?1, pending_bytes = 1, capacity_suspended = 0
                 WHERE singleton = 1",
                rusqlite::params![(max_segments - 1) as i64],
            )
            .unwrap();
    }
    let segment_error = replica
        .lock()
        .await
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            identity,
            &signing_key,
            vec![
                SyncRecord::new(
                    "node-a",
                    "node-a",
                    "traffic.v1",
                    1,
                    b"traffic:0".to_vec(),
                    b"sample".to_vec(),
                    false,
                ),
                SyncRecord::new(
                    "node-a",
                    "node-a",
                    "connections.v1",
                    1,
                    b"connections:0".to_vec(),
                    b"sample".to_vec(),
                    false,
                ),
            ],
            102,
            &[],
        )
        .unwrap_err();
    assert!(
        segment_error
            .to_string()
            .contains("source delivery journal capacity guard")
    );
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(uptime.capture_state().await.unwrap().suspended);
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute(
                "UPDATE source_delivery_journal_state
                 SET pending_segments = 1, pending_bytes = 1, capacity_suspended = 0
                 WHERE singleton = 1",
                [],
            )
            .unwrap();
    }
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(!uptime.capture_state().await.unwrap().suspended);

    // Quarantining the uptime stream pauses uptime while leaving non-uptime capture active.
    assert!(
        replica
            .lock()
            .await
            .record_local_source_stream_quarantine(&crate::history_sync::StreamQuarantine {
                source_node_id: "node-a".to_owned(),
                stream: crate::uptime_monitor::UPTIME_HISTORY_STREAM.to_owned(),
                quarantined_epoch: 1,
                receiver_watermark: 0,
                next_epoch: 2,
            })
            .unwrap()
    );
    let (journal_paused, quarantined) =
        super::super::source::prepare_source_capture(&replica, &uptime, true)
            .await
            .unwrap();
    assert!(!journal_paused);
    assert!(quarantined.contains(crate::uptime_monitor::UPTIME_HISTORY_STREAM));
    assert!(uptime.capture_state().await.unwrap().suspended);

    // Replay pages (`capture_live = false`) leave cached pause state untouched.
    uptime.set_journal_capture_paused(false);
    let (replay_paused, replay_quarantined) =
        super::super::source::prepare_source_capture(&replica, &uptime, false)
            .await
            .unwrap();
    assert!(replay_paused);
    assert!(replay_quarantined.is_empty());
    assert!(!uptime.journal_capture_paused());

    // Storage errors fail closed and pause uptime in both refresh and prepare paths.
    {
        let connection = rusqlite::Connection::open(directory.path().join("history.sqlite3"))
            .expect("open history database");
        connection
            .execute("DROP TABLE source_delivery_journal_state", [])
            .unwrap();
    }
    refresh_uptime_journal_capture_paused(&replica, &uptime).await;
    assert!(uptime.journal_capture_paused());
    uptime.set_journal_capture_paused(false);
    assert!(
        super::super::source::prepare_source_capture(&replica, &uptime, true)
            .await
            .is_err()
    );
    assert!(uptime.journal_capture_paused());

    // Error classifier matches both journal capacity guard and DegradedLowSpace only.
    assert!(super::super::source::is_capture_pause_error(
        &RepositoryRuntimeError::Storage("source delivery journal capacity guard".to_owned())
    ));
    assert!(super::super::source::is_capture_pause_error(
        &RepositoryRuntimeError::WriteStopped(
            crate::state::history_repository::control::HistoryWriteAvailability::DegradedLowSpace,
        )
    ));
    assert!(!super::super::source::is_capture_pause_error(
        &RepositoryRuntimeError::Storage("other error".to_owned())
    ));
}
