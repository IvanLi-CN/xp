use super::RepositoryRuntimeError;
use super::source_stream_quarantine_tests::*;
use ed25519_dalek::SigningKey;

#[test]
fn a_json_backend_node_can_still_reset_a_quarantined_stream() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    // A directory where the SQLite file would live forces the retained JSON fallback, where the
    // source journal is the in-memory window inside the control snapshot.
    std::fs::create_dir(temporary.path().join("history.sqlite3")).expect("block sqlite");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());
    assert!(
        !runtime.storage.is_sqlite(),
        "test must run on the JSON backend"
    );

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue traffic");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("traffic", epoch))
        .expect("record quarantine");

    // The preview must describe the rows apply will drop, even though there is no SQL table.
    let preview = runtime
        .source_stream_reset_preview("traffic")
        .expect("preview on the JSON backend");
    assert_eq!(
        preview.journal_pending_segments, 1,
        "the in-memory window is the journal here, so it must be counted"
    );

    // And apply must succeed: the documented escape hatch cannot be SQLite-only.
    runtime
        .apply_local_source_stream_reset("traffic", &preview.fingerprint)
        .expect("apply on the JSON backend");
    assert!(!runtime.local_source_stream_quarantined("traffic"));

    let reloaded = load(temporary.path());
    assert!(
        !reloaded.local_source_stream_quarantined("traffic"),
        "the reset must survive a restart on the JSON backend"
    );
}

#[test]
fn a_quarantined_stream_reports_its_terminal_state_ahead_of_a_capacity_guard() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue traffic");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("traffic", epoch))
        .expect("record quarantine");

    let status = runtime
        .source_delivery_status(100, false, u64::MAX)
        .expect("status");
    assert_eq!(
        status.state, "stream_quarantined",
        "the operator action must not be hidden behind a capacity flag the admission logic ignores"
    );
}

#[test]
fn a_successful_acknowledgement_persists_the_quarantine_with_the_dropped_rows() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());
    runtime.control_persist_interval_override = Some(std::time::Duration::from_secs(3_600));

    let segments = runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue traffic");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .acknowledge_with_stream_quarantines(
            &segments,
            &[quarantine("traffic", epoch)],
            101,
            "local",
            crate::state::history_storage::SourceDeliveryAttempt {
                now_unix_seconds: 101,
                attempts: 1,
                successes: 1,
                outcome: "success",
                target_repository_id: Some("repo-a".to_owned()),
            },
        )
        .expect("acknowledge quarantined page");
    assert!(runtime.local_source_stream_quarantined("traffic"));
    drop(runtime);

    // The row-deleting ACK must make the quarantine durable by itself.
    let mut runtime = load(temporary.path());
    assert!(
        runtime.local_source_stream_quarantined("traffic"),
        "the dropped rows and the quarantine must commit together"
    );
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        0
    );
    runtime.control_persist_interval_override = Some(std::time::Duration::from_secs(3_600));
    let epoch = runtime.snapshot.local_source.epoch();
    // A duplicate page whose rows are already gone must still commit a new terminal decision.
    runtime
        .acknowledge_with_stream_quarantines(
            &segments,
            &[quarantine("runtime", epoch)],
            102,
            "local",
            crate::state::history_storage::SourceDeliveryAttempt {
                now_unix_seconds: 102,
                attempts: 1,
                successes: 1,
                outcome: "success",
                target_repository_id: Some("repo-a".to_owned()),
            },
        )
        .expect("acknowledge duplicate page with a new quarantine");
    assert!(runtime.local_source_stream_quarantined("runtime"));
    drop(runtime);

    // The terminal decision and the dropped segments must commit together; a restart may not
    // resume capture for a stream the collector already rejected as forked.
    let reloaded = load(temporary.path());
    assert!(
        reloaded.local_source_stream_quarantined("traffic"),
        "the quarantine must survive restart with the acknowledged rows"
    );
    assert!(
        reloaded.local_source_stream_quarantined("runtime"),
        "a duplicate page with no remaining rows must still commit the new quarantine"
    );
    assert_eq!(
        reloaded
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        0
    );
}

#[test]
fn a_failed_acknowledgement_rolls_back_the_quarantine_it_applied() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    let segments = runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue traffic");
    let epoch = runtime.snapshot.local_source.epoch();

    // Force the acknowledgement's SQLite commit to fail after the quarantine was applied in
    // memory, which is the ordering the combined call has to undo.
    runtime
        .storage
        .set_query_only_for_test(true)
        .expect("enable SQLite write failure");
    let error = runtime
        .acknowledge_with_stream_quarantines(
            &segments,
            &[quarantine("traffic", epoch)],
            101,
            "local",
            crate::state::history_storage::SourceDeliveryAttempt {
                now_unix_seconds: 101,
                attempts: 1,
                successes: 1,
                outcome: "storage_error",
                target_repository_id: Some("repo-a".to_owned()),
            },
        )
        .expect_err("a query-only SQLite must reject the commit");
    assert!(
        matches!(error, RepositoryRuntimeError::Storage(_)),
        "{error:?}"
    );
    runtime
        .storage
        .set_query_only_for_test(false)
        .expect("disable SQLite write failure");

    // The commit never happened, so the stream must not be terminal and the row must still be
    // queued: a memory-only quarantine would stop capture while loosing the evidence behind it.
    assert!(
        !runtime.local_source_stream_quarantined("traffic"),
        "a rolled-back acknowledgement must not leave the stream terminal"
    );
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        1,
        "the unacknowledged row must stay pending"
    );
    let reloaded = load(temporary.path());
    assert!(
        !reloaded.local_source_stream_quarantined("traffic"),
        "and nothing may survive a restart either"
    );
}
