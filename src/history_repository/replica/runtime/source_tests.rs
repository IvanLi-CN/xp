use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::{
    LocalSourceState, LocalSourceStreamState, RepositoryReplicaRuntime, StoredGap, StoredSegment,
};
use crate::history_sync::{CanonicalSegment, Cursor, SignedSegment, SyncRecord};
use crate::state::history_repository::identity::{
    Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey,
};
use crate::state::history_repository::replica::RepositoryReplicaSegment;
use ed25519_dalek::SigningKey;

#[test]
fn stale_repository_rebuild_rotates_the_durable_source_epoch_before_resetting_sequences() {
    let mut state = LocalSourceState {
        epoch: 7,
        streams: BTreeMap::from([("runtime".to_owned(), LocalSourceStreamState::default())]),
        ..LocalSourceState::default()
    };
    state
        .rotate_after_repository_rebuild()
        .expect("rotate source epoch");
    assert_eq!(state.epoch, 8);
    assert!(state.streams.is_empty());
}

#[test]
fn stale_repository_rebuild_rejects_exhausted_source_epoch() {
    let mut state = LocalSourceState {
        epoch: i64::MAX as u64,
        ..LocalSourceState::default()
    };

    assert!(state.rotate_after_repository_rebuild().is_err());
    assert_eq!(state.epoch, i64::MAX as u64);
}

#[test]
fn disjoint_backpressure_ranges_remain_independent() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let storage = crate::state::history_repository::HistoryStorage::open(temporary.path());
    let mut runtime = RepositoryReplicaRuntime::empty(storage);
    runtime.snapshot.local_source.epoch = 7;

    runtime.record_local_source_backpressure_gap("runtime", 8, 8, 100);
    runtime.record_local_source_backpressure_gap("runtime", 10, 10, 120);

    let gaps = runtime.local_source_backpressure_gaps("node-a");
    assert_eq!(gaps.len(), 2);
    assert_eq!(gaps[0].stream, "runtime");
    assert_eq!((gaps[0].first_sequence, gaps[0].last_sequence), (8, 8));
    assert_eq!((gaps[1].first_sequence, gaps[1].last_sequence), (10, 10));
    assert!(gaps.iter().all(|gap| !gap.permanent));
}

#[test]
fn backpressure_gap_requests_rotate_across_the_repair_limit() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let storage = crate::state::history_repository::HistoryStorage::open(temporary.path());
    let mut runtime = RepositoryReplicaRuntime::empty(storage.clone());
    runtime.snapshot.local_source.epoch = 7;

    for index in 0..65 {
        let sequence = index * 2 + 1;
        runtime.record_local_source_backpressure_gap("runtime", sequence, sequence, sequence);
    }

    let first_page = runtime.local_source_backpressure_gaps("node-a");
    assert!(
        runtime
            .snapshot
            .local_source
            .backpressure_gap_cursor
            .is_none()
    );
    runtime
        .commit_local_source_gap_page(&first_page)
        .expect("commit first gap page");
    runtime
        .persist_control_state()
        .expect("persist first gap cursor");
    let mut restarted = RepositoryReplicaRuntime::load(storage).expect("reload runtime");
    let second_page = restarted.local_source_backpressure_gaps("node-a");
    assert_eq!(first_page.len(), 64);
    assert_eq!(second_page.len(), 64);
    let all_sequences = first_page
        .iter()
        .chain(&second_page)
        .map(|gap| gap.first_sequence)
        .collect::<BTreeSet<_>>();
    assert_eq!(all_sequences.len(), 65);
    assert!(all_sequences.contains(&129));
}

#[test]
fn failed_gap_delivery_does_not_advance_the_page_cursor() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let storage = crate::state::history_repository::HistoryStorage::open(temporary.path());
    let mut runtime = RepositoryReplicaRuntime::empty(storage);
    runtime.snapshot.local_source.epoch = 7;
    for index in 0..65 {
        let sequence = index * 2 + 1;
        runtime.record_local_source_backpressure_gap("runtime", sequence, sequence, sequence);
    }

    let first_page = runtime.local_source_backpressure_gaps("node-a");
    assert_eq!(first_page.len(), 64);
    assert!(
        runtime
            .snapshot
            .local_source
            .backpressure_gap_cursor
            .is_none()
    );
    runtime
        .commit_local_source_gap_page(&first_page)
        .expect("commit delivered gap page");
    let second_page = runtime.local_source_backpressure_gaps("node-a");
    assert_eq!(second_page.len(), 64);
    assert!(second_page.iter().any(|gap| gap.first_sequence == 129));
}

#[test]
fn backpressure_gap_page_prioritizes_the_gap_before_the_pending_segment() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let storage = crate::state::history_repository::HistoryStorage::open(temporary.path());
    let mut runtime = RepositoryReplicaRuntime::empty(storage);
    runtime.snapshot.local_source.epoch = 7;
    runtime.snapshot.local_source.streams.insert(
        "runtime".to_owned(),
        LocalSourceStreamState {
            next_sequence: 130,
            ..LocalSourceStreamState::default()
        },
    );
    runtime.record_local_source_backpressure_gap("runtime", 120, 129, 100);
    for index in 0..64 {
        let sequence = index * 2 + 1_000;
        runtime.record_local_source_backpressure_gap("runtime", sequence, sequence, 100);
    }
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity");
    let pending = runtime
        .queue_local_source_segment(
            "cluster-a",
            identity,
            &signing_key,
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                b"runtime:130".to_vec(),
                b"sample".to_vec(),
                false,
            )],
            100,
        )
        .expect("queue segment")
        .expect("pending segment");

    let gaps = runtime.local_source_gaps_for_segments("node-a", &[pending]);
    assert_eq!(gaps.len(), 64);
    assert!(
        gaps.iter()
            .any(|gap| (gap.first_sequence, gap.last_sequence) == (120, 129))
    );
}

#[test]
fn local_source_delivery_bridges_an_existing_retention_gap_once() {
    let temporary = tempfile::tempdir().expect("repository directory");
    let key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity");
    let mut runtime = RepositoryReplicaRuntime::load(
        crate::state::history_repository::HistoryStorage::open(temporary.path()),
    )
    .expect("runtime");

    let first = CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", 7, "runtime", 0).expect("cursor"),
        vec![SyncRecord::new(
            "node-a",
            "node-a",
            "runtime.v1",
            1,
            b"first".to_vec(),
            b"sample".to_vec(),
            false,
        )],
        None,
        10,
        11,
    )
    .expect("segment")
    .sign(&key)
    .expect("signature");
    runtime
        .receive_wire(
            "cluster-a",
            &source_identity,
            &first.wire_bytes().expect("wire"),
            11,
        )
        .expect("seed receiver chain");
    runtime
        .merge_replica_gaps_in_memory(&[
            crate::state::history_repository::replica::RepositoryReplicaGap {
                source_node_id: "node-a".to_owned(),
                source_epoch: 7,
                stream: "runtime".to_owned(),
                first_sequence: 1,
                last_sequence: 2,
                start_unix_seconds: 0,
                end_unix_seconds: 12,
                permanent: true,
                reason: Some("source_retention_expired".to_owned()),
            },
        ])
        .expect("retain source gap evidence");
    runtime.snapshot.local_source.epoch = 7;
    runtime.snapshot.local_source.streams.insert(
        "runtime".to_owned(),
        LocalSourceStreamState {
            next_sequence: 3,
            previous_segment_hash: Some([7; 32]),
            ..LocalSourceStreamState::default()
        },
    );

    runtime
        .queue_local_source_segment(
            "cluster-a",
            source_identity.clone(),
            &key,
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                b"after-gap".to_vec(),
                b"sample".to_vec(),
                false,
            )],
            13,
        )
        .expect("queue source segment")
        .expect("pending source segment");
    runtime
        .queue_local_source_segment(
            "cluster-a",
            source_identity.clone(),
            &key,
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                b"tombstone".to_vec(),
                b"sample".to_vec(),
                true,
            )],
            14,
        )
        .expect("queue tombstone source segment");
    let page = runtime.local_source_pending_segments_page();
    assert_eq!(page.len(), 2);
    assert_eq!(
        SignedSegment::from_wire(&page[0].wire)
            .expect("decode first page segment")
            .canonical()
            .first_cursor()
            .stream(),
        "tombstone"
    );
    let gaps = runtime.local_source_gaps_for_segments("node-a", &page);
    assert_eq!(gaps.len(), 1);
    assert_eq!((gaps[0].first_sequence, gaps[0].last_sequence), (1, 2));
    assert_eq!(gaps[0].reason.as_deref(), Some("source_retention_expired"));

    runtime.snapshot.gaps[0].reason = Some("fork_detected".to_owned());
    assert!(
        runtime
            .local_source_gaps_for_segments("node-a", &page)
            .is_empty()
    );
    runtime.snapshot.gaps[0].reason = Some("source_retention_expired".to_owned());

    let receipts = runtime
        .receive_wire_batch_from_repository_with_gaps(
            "cluster-a",
            &page,
            &gaps,
            14,
            &["local".to_owned()],
            "local",
        )
        .expect("tombstone-first page preserves retained anchor evidence");
    assert_eq!(receipts.len(), 2);
    assert!(runtime.snapshot.gaps.iter().any(|gap| {
        gap.source_node_id == "node-a"
            && gap.stream == "runtime"
            && gap.first_sequence == 1
            && gap.last_sequence == 2
            && gap.reason.as_deref() == Some("source_retention_expired")
    }));
}

#[test]
fn local_source_page_splits_when_retained_gap_evidence_reaches_the_limit() {
    let temporary = tempfile::tempdir().expect("repository directory");
    let key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity");
    let mut runtime = RepositoryReplicaRuntime::empty(
        crate::state::history_repository::HistoryStorage::open(temporary.path()),
    );
    runtime.snapshot.local_source.epoch = 7;
    runtime.snapshot.gaps = (0..65)
        .map(|index| StoredGap {
            source_node_id: "node-a".to_owned(),
            source_epoch: 7,
            stream: format!("retained-{index:02}"),
            first_sequence: 0,
            last_sequence: 0,
            start_unix_seconds: 0,
            end_unix_seconds: 1,
            permanent: true,
            reason: Some("source_retention_expired".to_owned()),
        })
        .collect();

    for index in 0..65 {
        let stream = format!("retained-{index:02}");
        let signed = CanonicalSegment::new(
            "cluster-a",
            Cursor::new("node-a", 7, &stream, 1).expect("cursor"),
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                format!("retained-{index}").into_bytes(),
                b"sample".to_vec(),
                false,
            )],
            None,
            1,
            1,
        )
        .expect("segment")
        .sign(&key)
        .expect("signature");
        let wire = signed.wire_bytes().expect("wire");
        runtime.snapshot.local_source.streams.insert(
            stream,
            LocalSourceStreamState {
                next_sequence: 2,
                pending: VecDeque::from([StoredSegment {
                    id: format!("retained-{index}"),
                    closed_at_unix_seconds: 1,
                    identity: source_identity.clone(),
                    wire,
                }]),
                ..LocalSourceStreamState::default()
            },
        );
    }

    let page = runtime.local_source_pending_segments_page_with_budget(256, 1024 * 1024);
    assert_eq!(page.len(), 64);
    assert_eq!(
        runtime
            .local_source_gaps_for_segments("node-a", &page)
            .len(),
        64
    );
}

#[test]
fn backpressure_gap_page_keeps_the_first_pending_predecessor_after_the_limit() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let storage = crate::state::history_repository::HistoryStorage::open(temporary.path());
    let mut runtime = RepositoryReplicaRuntime::empty(storage);
    runtime.snapshot.local_source.epoch = 7;
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity");

    let mut pending = Vec::with_capacity(65);
    for index in 0..64 {
        let stream = format!("stream-{index:02}");
        runtime.record_local_source_backpressure_gap(&stream, 0, 0, 100);
        let wire = CanonicalSegment::new(
            "cluster-a",
            Cursor::new("node-a", 7, &stream, 1).expect("cursor"),
            vec![SyncRecord::new(
                "node-a",
                "node-a",
                "runtime.v1",
                1,
                format!("pending-{index}").into_bytes(),
                b"sample".to_vec(),
                false,
            )],
            None,
            100,
            100,
        )
        .expect("segment")
        .sign(&signing_key)
        .expect("sign segment")
        .wire_bytes()
        .expect("wire");
        pending.push(RepositoryReplicaSegment {
            identity: source_identity.clone(),
            wire,
        });
    }
    runtime.record_local_source_backpressure_gap("zz-stream", 0, 0, 100);
    let wire = CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", 7, "zz-stream", 1).expect("cursor"),
        vec![SyncRecord::new(
            "node-a",
            "node-a",
            "runtime.v1",
            1,
            b"first".to_vec(),
            b"sample".to_vec(),
            false,
        )],
        None,
        100,
        100,
    )
    .expect("first segment")
    .sign(&signing_key)
    .expect("sign first segment")
    .wire_bytes()
    .expect("first wire");
    pending.insert(
        0,
        RepositoryReplicaSegment {
            identity: source_identity,
            wire,
        },
    );

    let gaps = runtime.local_source_gaps_for_segments("node-a", &pending);
    assert_eq!(gaps.len(), 64);
    assert!(
        gaps.iter()
            .any(|gap| gap.stream == "zz-stream" && gap.last_sequence == 0),
        "the first pending segment predecessor must survive the gap page limit"
    );
}

#[test]
fn failed_sqlite_control_write_reports_read_only_degradation() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let storage = crate::state::history_repository::HistoryStorage::open(temporary.path());
    let mut runtime = RepositoryReplicaRuntime::load(storage.clone()).expect("runtime");
    storage
        .set_query_only_for_test(true)
        .expect("enable SQLite write failure");

    assert!(
        runtime
            .record_local_source_collector_delivery("repository-a", "repository-a", false)
            .is_err()
    );
    assert_eq!(
        runtime
            .runtime_status(12)
            .expect("degraded status remains readable")
            .storage_mode,
        "sqlite_degraded"
    );
}

#[test]
fn a_repository_rebuild_keeps_source_quarantines_and_their_abandoned_epoch() {
    let mut state = LocalSourceState {
        epoch: 7,
        quarantined_streams: BTreeMap::from([(
            "traffic".to_owned(),
            crate::history_sync::StreamQuarantine {
                source_node_id: xp_test_fixtures::node_id_fixture17().to_owned(),
                stream: "traffic".to_owned(),
                quarantined_epoch: 7,
                receiver_watermark: 3,
                next_epoch: 8,
            },
        )]),
        ..LocalSourceState::default()
    };
    state
        .rotate_after_repository_rebuild()
        .expect("rotate source epoch");

    // A rebuild clears repository history but not the source outbox, so the terminal stream must
    // survive; otherwise its still-queued rows are re-delivered and the collector's pre-rotation
    // rejection can never re-arm the entry.
    assert!(
        state.quarantined_streams.contains_key("traffic"),
        "a rebuild must not clear a source quarantine"
    );
    assert_eq!(
        state.stream_epoch("traffic"),
        7,
        "the quarantined stream must keep the epoch its rows were signed at"
    );
    assert_eq!(state.epoch, 8, "the node epoch still rotates forward");
}

fn source_test_identity() -> RepositoryNodeIdentity {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity")
}

fn source_test_runtime_record(key: &[u8]) -> SyncRecord {
    SyncRecord::new(
        "node-a",
        "node-a",
        "runtime.v1",
        1,
        key.to_vec(),
        b"sample".to_vec(),
        false,
    )
}

fn source_test_traffic_record(key: &[u8]) -> SyncRecord {
    SyncRecord::new(
        "node-a",
        "node-a",
        "traffic.v1",
        1,
        key.to_vec(),
        b"sample".to_vec(),
        false,
    )
}

fn source_test_tombstone_record(key: &[u8]) -> SyncRecord {
    SyncRecord::new(
        "node-a",
        "node-a",
        "runtime.v1",
        1,
        key.to_vec(),
        b"{}".to_vec(),
        true,
    )
}

fn load_source_test_runtime(path: &std::path::Path) -> RepositoryReplicaRuntime {
    RepositoryReplicaRuntime::load(crate::state::history_repository::HistoryStorage::open(path))
        .expect("runtime")
}

fn source_test_quarantine(stream: &str, epoch: u64) -> crate::history_sync::StreamQuarantine {
    crate::history_sync::StreamQuarantine {
        source_node_id: "node-a".to_owned(),
        stream: stream.to_owned(),
        quarantined_epoch: epoch,
        receiver_watermark: 0,
        next_epoch: epoch.saturating_add(1),
    }
}

fn assert_streams_reset(runtime: &RepositoryReplicaRuntime, streams: &[&str]) {
    for stream in streams {
        let state = runtime
            .snapshot
            .local_source
            .streams
            .get(*stream)
            .expect("stream state");
        assert_eq!(state.next_sequence, 0);
        assert_eq!(state.previous_segment_hash, None);
        assert!(state.pending.is_empty());
    }
}

fn assert_no_deletion_markers(runtime: &RepositoryReplicaRuntime) {
    assert!(
        runtime
            .snapshot
            .local_source
            .deletion_marker_keys
            .is_empty()
    );
}

#[test]
fn adopted_epoch_discards_the_abandoned_journal_and_starts_a_fresh_chain() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = source_test_identity();
    let mut runtime = load_source_test_runtime(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity.clone(),
            &signing_key,
            vec![
                source_test_runtime_record(b"runtime:first"),
                source_test_traffic_record(b"traffic:first"),
                source_test_tombstone_record(b"runtime:deleted"),
            ],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue abandoned chain");
    let abandoned_epoch = runtime.snapshot.local_source.epoch();
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        3
    );
    assert!(
        !runtime
            .snapshot
            .local_source
            .deletion_marker_keys
            .is_empty(),
        "the abandoned tombstone must arm its deletion marker"
    );
    drop(runtime);
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3"))
        .expect("open history database");
    connection
        .execute(
            "UPDATE source_delivery_journal_state
             SET capacity_suspended = 1, replay_stream_cursor = 'runtime'
             WHERE singleton = 1",
            [],
        )
        .expect("suspend the abandoned journal");
    drop(connection);
    let mut runtime = load_source_test_runtime(temporary.path());
    assert!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary before adoption")
            .capacity_suspended,
        "the test must start from a suspended journal"
    );

    assert!(
        runtime
            .adopt_rejected_source_epoch(abandoned_epoch + 1)
            .expect("adopt rejected epoch")
    );
    assert_eq!(
        runtime.snapshot.local_source.epoch(),
        abandoned_epoch + 1,
        "the source must move to the epoch the receiver named"
    );
    let summary = runtime
        .storage
        .source_delivery_journal_summary()
        .expect("summary after adoption");
    assert_eq!(
        summary.pending_segments, 0,
        "the abandoned chain must leave the journal with the epoch change"
    );
    assert_eq!(summary.pending_bytes, 0);
    assert!(
        !summary.capacity_suspended,
        "discarding the abandoned rows must clear the capacity guard"
    );
    assert_streams_reset(&runtime, &["runtime", "traffic", "tombstone"]);
    assert_no_deletion_markers(&runtime);

    drop(runtime);
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3"))
        .expect("open history database");
    let (capacity_suspended, replay_cursor): (i64, Option<String>) = connection
        .query_row(
            "SELECT capacity_suspended, replay_stream_cursor
             FROM source_delivery_journal_state WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read journal state");
    assert_eq!(capacity_suspended, 0);
    assert_eq!(
        replay_cursor, None,
        "the replay cursor must not name a drained stream"
    );
    drop(connection);

    let mut reloaded = load_source_test_runtime(temporary.path());
    assert_eq!(
        reloaded.snapshot.local_source.epoch(),
        abandoned_epoch + 1,
        "adoption must persist the new epoch with the discarded rows"
    );
    assert_streams_reset(&reloaded, &["runtime", "traffic", "tombstone"]);
    assert_no_deletion_markers(&reloaded);

    let queued = reloaded
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![source_test_runtime_record(b"runtime:fresh")],
            101,
            &["repo-a".to_owned()],
        )
        .expect("queue fresh chain");
    let canonical = SignedSegment::from_wire(&queued[0].wire)
        .expect("decode")
        .canonical()
        .clone();
    assert_eq!(canonical.first_cursor().source_epoch(), abandoned_epoch + 1);
    assert_eq!(canonical.first_cursor().sequence(), 0);
    assert_eq!(
        canonical.previous_segment_hash(),
        None,
        "the receiver only accepts a fresh chain for a forward epoch jump"
    );
}

#[test]
fn reload_repairs_rows_left_behind_by_a_legacy_adopted_epoch() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = source_test_identity();
    let mut runtime = load_source_test_runtime(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity.clone(),
            &signing_key,
            vec![
                source_test_runtime_record(b"runtime:first"),
                source_test_traffic_record(b"traffic:first"),
                source_test_tombstone_record(b"runtime:deleted"),
            ],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue abandoned chain");
    let abandoned_epoch = runtime.snapshot.local_source.epoch();
    assert!(
        !runtime
            .snapshot
            .local_source
            .deletion_marker_keys
            .is_empty()
    );
    // Reproduce the durable state the previous adoption code left behind: the epoch moved and
    // sequences restarted, but the journal rows and predecessor hashes stayed on the old chain.
    runtime.snapshot.local_source.epoch = abandoned_epoch + 1;
    for state in runtime.snapshot.local_source.streams.values_mut() {
        state.next_sequence = 0;
        state.pending.clear();
        state.backpressured_records = 0;
    }
    runtime
        .snapshot
        .local_source
        .streams
        .get_mut("traffic")
        .expect("traffic stream")
        .epoch = abandoned_epoch;
    runtime.snapshot.local_source.replay_window_cursor = Some("runtime".to_owned());
    runtime
        .persist_control_state()
        .expect("persist legacy adopted epoch");
    drop(runtime);

    let reloaded = load_source_test_runtime(temporary.path());
    let summary = reloaded
        .storage
        .source_delivery_journal_summary()
        .expect("summary after reload");
    assert_eq!(
        summary.pending_segments, 0,
        "reload must discard rows from the abandoned epoch"
    );
    assert_eq!(summary.pending_bytes, 0);
    assert_streams_reset(&reloaded, &["runtime", "traffic", "tombstone"]);
    let traffic = reloaded
        .snapshot
        .local_source
        .streams
        .get("traffic")
        .expect("traffic stream");
    assert_eq!(
        traffic.epoch, 0,
        "a repaired stream drops its explicit epoch"
    );
    assert_eq!(traffic.epoch_or(abandoned_epoch + 1), abandoned_epoch + 1);
    assert_no_deletion_markers(&reloaded);
    assert_eq!(reloaded.snapshot.local_source.replay_window_cursor, None);
    drop(reloaded);

    let mut reloaded = load_source_test_runtime(temporary.path());
    assert_eq!(reloaded.snapshot.local_source.epoch(), abandoned_epoch + 1);
    assert_streams_reset(&reloaded, &["runtime", "traffic", "tombstone"]);

    let queued = reloaded
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![source_test_runtime_record(b"runtime:repaired")],
            101,
            &["repo-a".to_owned()],
        )
        .expect("queue after repair");
    let canonical = SignedSegment::from_wire(&queued[0].wire)
        .expect("decode")
        .canonical()
        .clone();
    assert_eq!(canonical.first_cursor().source_epoch(), abandoned_epoch + 1);
    assert_eq!(canonical.first_cursor().sequence(), 0);
    assert_eq!(canonical.previous_segment_hash(), None);
}

#[test]
fn adopting_an_epoch_keeps_a_quarantined_stream_until_operator_reset() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = source_test_identity();
    let mut runtime = load_source_test_runtime(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![
                source_test_runtime_record(b"runtime:first"),
                source_test_traffic_record(b"traffic:first"),
            ],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue both streams");
    let abandoned_epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&source_test_quarantine("traffic", abandoned_epoch))
        .expect("record traffic quarantine");

    assert!(
        runtime
            .adopt_rejected_source_epoch(abandoned_epoch + 1)
            .expect("adopt rejected epoch")
    );
    assert!(
        runtime.local_source_stream_quarantined("traffic"),
        "a quarantined stream awaits an explicit operator reset"
    );
    let summary = runtime
        .storage
        .source_delivery_journal_summary()
        .expect("summary");
    assert_eq!(
        summary.pending_segments, 1,
        "the quarantined stream keeps its evidence row while the abandoned chain is dropped"
    );
    let traffic_usage = runtime
        .storage
        .source_delivery_journal_stream_usage("traffic", abandoned_epoch + 1)
        .expect("traffic usage");
    assert_eq!(
        traffic_usage.0, 1,
        "the retained evidence row belongs to the quarantined stream"
    );
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_stream_usage("runtime", abandoned_epoch + 1)
            .expect("runtime usage"),
        (0, 0),
        "the abandoned non-quarantined row must be dropped"
    );
    assert_eq!(
        runtime.local_source_next_sequence("traffic"),
        Some(1),
        "adoption must not reset a quarantined stream's chain"
    );
    let preview = runtime
        .source_stream_reset_preview("traffic")
        .expect("reset preview");
    assert_eq!(
        preview.abandoned_epoch, abandoned_epoch,
        "adoption must pin the quarantined stream's abandoned epoch"
    );
    assert_eq!(
        preview.next_epoch,
        abandoned_epoch + 1,
        "the reset target must stay the epoch the receiver asked for"
    );
}

#[test]
fn legacy_repair_advances_a_stream_epoch_at_or_above_the_node_epoch() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = source_test_identity();
    let mut runtime = load_source_test_runtime(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity.clone(),
            &signing_key,
            vec![source_test_traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue abandoned chain");
    let abandoned_epoch = runtime.snapshot.local_source.epoch();
    runtime.snapshot.local_source.epoch = abandoned_epoch + 1;
    let traffic = runtime
        .snapshot
        .local_source
        .streams
        .get_mut("traffic")
        .expect("traffic stream");
    traffic.epoch = abandoned_epoch + 1;
    traffic.next_sequence = 0;
    traffic.pending.clear();
    runtime
        .persist_control_state()
        .expect("persist legacy adopted epoch");
    drop(runtime);

    let mut reloaded = load_source_test_runtime(temporary.path());
    assert_eq!(
        reloaded
            .snapshot
            .local_source
            .streams
            .get("traffic")
            .expect("traffic stream")
            .epoch,
        abandoned_epoch + 2,
        "an explicit epoch at the node epoch must move past the abandoned chain"
    );
    let queued = reloaded
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![source_test_traffic_record(b"traffic:repaired")],
            101,
            &["repo-a".to_owned()],
        )
        .expect("queue after repair");
    let canonical = SignedSegment::from_wire(&queued[0].wire)
        .expect("decode")
        .canonical()
        .clone();
    assert_eq!(canonical.first_cursor().source_epoch(), abandoned_epoch + 2);
    assert_eq!(canonical.first_cursor().sequence(), 0);
    assert_eq!(canonical.previous_segment_hash(), None);
}
