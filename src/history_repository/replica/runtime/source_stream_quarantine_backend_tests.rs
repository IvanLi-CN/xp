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
