use super::*;
use crate::history_sync::{CanonicalSegment, Cursor, SyncRecord};
use crate::state::history_repository::HistoryStorage;
use crate::state::history_repository::identity::{
    Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey,
};
use crate::state::history_storage::SourceDeliveryJournalRow;
use ed25519_dalek::SigningKey;
use sha2::{Digest as _, Sha256};

fn source_identity() -> RepositoryNodeIdentity {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity")
}

fn journal_row(
    key: &SigningKey,
    identity: &RepositoryNodeIdentity,
    stream: &str,
    epoch: u64,
    sequence: u64,
) -> SourceDeliveryJournalRow {
    let wire = CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", epoch, stream, sequence).expect("cursor"),
        vec![SyncRecord::new(
            "node-a",
            "node-a",
            "runtime.v1",
            1,
            format!("{stream}:{epoch}:{sequence}").into_bytes(),
            b"sample".to_vec(),
            false,
        )],
        None,
        sequence,
        sequence,
    )
    .expect("segment")
    .sign(key)
    .expect("sign segment")
    .wire_bytes()
    .expect("encode segment");
    SourceDeliveryJournalRow {
        id: hex::encode(Sha256::digest(&wire)),
        stream: stream.to_owned(),
        closed_at_unix_seconds: sequence,
        identity: identity.clone(),
        wire,
    }
}

fn set_replay_cursor(path: &std::path::Path, stream: &str) {
    let connection =
        rusqlite::Connection::open(path.join("history.sqlite3")).expect("open history database");
    connection
        .execute(
            "UPDATE source_delivery_journal_state
             SET replay_stream_cursor = ?1, capacity_suspended = 0
             WHERE singleton = 1",
            [stream],
        )
        .expect("set replay cursor");
}

fn replay_cursor(path: &std::path::Path) -> Option<String> {
    rusqlite::Connection::open(path.join("history.sqlite3"))
        .expect("open history database")
        .query_row(
            "SELECT replay_stream_cursor
             FROM source_delivery_journal_state WHERE singleton = 1",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .expect("read replay cursor")
}

#[test]
fn epoch_discard_keeps_the_replay_cursor_while_the_stream_still_has_rows() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let key = SigningKey::from_bytes(&[11; 32]);
    let identity = source_identity();
    let storage = HistoryStorage::open(temporary.path());
    storage
        .append_source_delivery_journal(&[
            journal_row(&key, &identity, "runtime", 1, 0),
            journal_row(&key, &identity, "runtime", 2, 0),
            journal_row(&key, &identity, "traffic", 1, 0),
        ])
        .expect("append journal rows");
    set_replay_cursor(temporary.path(), "runtime");

    let discarded = storage
        .discard_source_delivery_journal_before_epochs(
            &[("runtime".to_owned(), 2), ("traffic".to_owned(), 2)],
            None,
        )
        .expect("discard abandoned rows");
    assert_eq!(discarded, 2, "both abandoned epoch-1 rows must be dropped");
    assert_eq!(
        replay_cursor(temporary.path()).as_deref(),
        Some("runtime"),
        "the cursor stream still has a row in the adopted epoch"
    );

    let discarded = storage
        .discard_source_delivery_journal_before_epochs(&[("runtime".to_owned(), 3)], None)
        .expect("discard the last runtime row");
    assert_eq!(discarded, 1);
    assert_eq!(
        replay_cursor(temporary.path()),
        None,
        "a cursor stream that drained must not stay selected"
    );
    let summary = storage.source_delivery_journal_summary().expect("summary");
    assert_eq!(summary.pending_segments, 0);
}

#[test]
fn epoch_discard_keeps_the_capacity_guard_above_the_resume_threshold() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let key = SigningKey::from_bytes(&[11; 32]);
    let identity = source_identity();
    let storage = HistoryStorage::open(temporary.path());
    storage
        .append_source_delivery_journal(&[journal_row(&key, &identity, "runtime", 1, 0)])
        .expect("append journal row");
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3"))
        .expect("open history database");
    connection
        .execute(
            "UPDATE source_delivery_journal_state
             SET pending_segments = 19000,
                 pending_bytes = 120 * 1024 * 1024,
                 capacity_suspended = 1
             WHERE singleton = 1",
            [],
        )
        .expect("raise journal usage above the resume threshold");
    drop(connection);

    let discarded = storage
        .discard_source_delivery_journal_before_epochs(&[("runtime".to_owned(), 2)], None)
        .expect("discard old row");
    assert_eq!(discarded, 1);
    let summary = storage.source_delivery_journal_summary().expect("summary");
    assert_eq!(summary.pending_segments, 18_999);
    assert!(
        summary.capacity_suspended,
        "remaining usage above the resume threshold keeps the guard shut"
    );
}

#[test]
fn legacy_repair_clears_the_replay_window_cursor() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let key = SigningKey::from_bytes(&[11; 32]);
    let mut runtime =
        RepositoryReplicaRuntime::load(HistoryStorage::open(temporary.path())).expect("runtime");
    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity(),
            &key,
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                b"runtime:first".to_vec(),
                b"sample".to_vec(),
                false,
            )],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue abandoned chain");
    let abandoned_epoch = runtime.snapshot.local_source.epoch();
    runtime.snapshot.local_source.epoch = abandoned_epoch + 1;
    let state = runtime
        .snapshot
        .local_source
        .streams
        .get_mut("runtime")
        .expect("runtime stream");
    state.next_sequence = 0;
    state.pending.clear();
    runtime.snapshot.local_source.replay_window_cursor = Some("runtime".to_owned());

    let discarded = runtime
        .repair_adopted_source_epoch_state()
        .expect("repair legacy adopted epoch");
    assert!(discarded >= 1, "the abandoned journal row must be dropped");
    assert_eq!(
        runtime.snapshot.local_source.replay_window_cursor, None,
        "legacy repair must clear the replay window cursor"
    );
}
