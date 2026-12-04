use super::*;

#[test]
fn sequence_summary_digest_is_independent_of_replica_arrival_time() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let summarize = |path: &std::path::Path, received_at| {
        let storage = HistoryStorage::open(path);
        let row = RepositoryHistoryRecordRow {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence: 1,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "schema".to_owned(),
            schema_version: 1,
            record_key: b"key".to_vec(),
            tombstone: false,
            observed_start_unix_seconds: 10,
            observed_end_unix_seconds: 10,
            received_at_unix_seconds: received_at,
            aggregate_complete: Some(true),
            aggregate_start_unix_seconds: Some(10),
            aggregate_end_unix_seconds: Some(10),
            payload: b"same canonical history".to_vec(),
        };
        storage.upsert_repository_history_records(&[row]).unwrap();
        storage
            .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 0)
            .unwrap();
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap()
    };
    assert_eq!(summarize(first.path(), 11), summarize(second.path(), 999));
}

#[test]
fn sequence_summary_digest_ignores_received_time_inside_stored_record_payload() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let summarize = |path: &std::path::Path, received_at| {
        let storage = HistoryStorage::open(path);
        let payload = serde_json::to_vec(&serde_json::json!({
            "observed_at_unix_seconds": 10,
            "received_at_unix_seconds": received_at,
            "source_node_id": "source",
            "source_epoch": 1,
            "stream": "runtime",
            "sequence": 1,
            "subject_node_id": "subject",
            "observer_node_id": "observer",
            "schema_id": "schema",
            "schema_version": 1,
            "record_key": [107, 101, 121],
            "payload": [99, 97, 110, 111, 110, 105, 99],
            "tombstone": false
        }))
        .unwrap();
        storage
            .upsert_repository_history_records(&[RepositoryHistoryRecordRow {
                source_node_id: "source".to_owned(),
                source_epoch: 1,
                stream: "runtime".to_owned(),
                sequence: 1,
                subject_node_id: "subject".to_owned(),
                observer_node_id: "observer".to_owned(),
                schema_id: "schema".to_owned(),
                schema_version: 1,
                record_key: b"key".to_vec(),
                tombstone: false,
                observed_start_unix_seconds: 10,
                observed_end_unix_seconds: 10,
                received_at_unix_seconds: received_at,
                aggregate_complete: Some(true),
                aggregate_start_unix_seconds: Some(10),
                aggregate_end_unix_seconds: Some(10),
                payload,
            }])
            .unwrap();
        storage
            .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 0)
            .unwrap();
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap()
    };
    assert_eq!(summarize(first.path(), 11), summarize(second.path(), 999));
}

#[test]
fn canonical_digest_revision_marks_existing_v3_blocks_dirty() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    let record = RepositoryHistoryRecordRow {
        source_node_id: "source".to_owned(),
        source_epoch: 1,
        stream: "runtime".to_owned(),
        sequence: 1,
        subject_node_id: "subject".to_owned(),
        observer_node_id: "observer".to_owned(),
        schema_id: "schema".to_owned(),
        schema_version: 1,
        record_key: b"key".to_vec(),
        tombstone: false,
        observed_start_unix_seconds: 10,
        observed_end_unix_seconds: 10,
        received_at_unix_seconds: 11,
        aggregate_complete: Some(true),
        aggregate_start_unix_seconds: Some(10),
        aggregate_end_unix_seconds: Some(10),
        payload: b"payload".to_vec(),
    };
    storage
        .upsert_repository_history_records(&[record])
        .unwrap();
    storage
        .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 0)
        .unwrap();
    assert!(
        storage
            .repository_history_dirty_sequence_summary_blocks(16)
            .unwrap()
            .is_empty()
    );

    storage
        .mark_all_repository_history_sequence_summary_blocks_dirty()
        .unwrap();
    assert_eq!(
        storage
            .repository_history_dirty_sequence_summary_blocks(16)
            .unwrap(),
        vec![("source".to_owned(), 1, "runtime".to_owned(), 0)]
    );
}

#[test]
fn sequence_summary_block_rebuild_is_incremental_and_tombstone_safe() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    storage
        .write(REPOSITORY_REPLICA_KEY, br#"{"external_history":true}"#)
        .unwrap();
    let row = |sequence: u64, payload: &[u8]| RepositoryHistoryRecordRow {
        source_node_id: "source".to_owned(),
        source_epoch: 1,
        stream: "runtime".to_owned(),
        sequence,
        subject_node_id: "subject".to_owned(),
        observer_node_id: "observer".to_owned(),
        schema_id: "schema".to_owned(),
        schema_version: 1,
        record_key: b"key".to_vec(),
        tombstone: false,
        observed_start_unix_seconds: sequence,
        observed_end_unix_seconds: sequence,
        received_at_unix_seconds: sequence,
        aggregate_complete: Some(true),
        aggregate_start_unix_seconds: Some(sequence),
        aggregate_end_unix_seconds: Some(sequence),
        payload: payload.to_vec(),
    };
    storage
        .upsert_repository_history_records(&[row(0, b"zero"), row(1, b"one"), row(4096, b"two")])
        .unwrap();
    let (migrated, _, complete) = storage
        .repository_history_sequence_summary_migration_page(None, 16)
        .unwrap();
    assert!(complete);
    assert!(migrated.contains(&("source".to_owned(), 1, "runtime".to_owned(), 0)));
    let dirty = storage
        .repository_history_dirty_sequence_summary_blocks(16)
        .unwrap();
    assert_eq!(dirty.len(), 2);
    for (_, epoch, stream, block) in dirty {
        storage
            .rebuild_repository_history_sequence_summary_block("source", epoch, &stream, block)
            .unwrap();
    }
    let blocks = storage
        .repository_history_sequence_summary_blocks()
        .unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].record_count, 2);

    // Reopen an actual predecessor schema with clean, unversioned digests. Historical rows
    // stay in the same database; only metadata becomes unavailable until bounded rebuilding.
    drop(storage);
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3")).unwrap();
    connection
        .execute_batch(
            "DROP TRIGGER repository_history_sequence_summary_insert;
             DROP TRIGGER repository_history_sequence_summary_update;
             DROP TRIGGER repository_history_sequence_summary_delete;
             ALTER TABLE repository_history_sequence_summary_blocks
               DROP COLUMN digest_version;
             ALTER TABLE repository_history_sequence_summary_blocks
               DROP COLUMN dirty_at;
             ALTER TABLE repository_history_sequence_summary_blocks
               DROP COLUMN append_only;",
        )
        .unwrap();
    connection
        .execute(
            "UPDATE repository_history_sequence_summary_blocks
        SET digest = zeroblob(32), dirty = 0",
            [],
        )
        .unwrap();
    drop(connection);
    let storage = HistoryStorage::open(temporary.path());
    assert_eq!(storage.repository_history_record_count().unwrap(), 3);
    assert!(
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap()
            .is_empty()
    );
    let dirty = storage
        .repository_history_dirty_sequence_summary_blocks(16)
        .unwrap();
    assert_eq!(dirty.len(), 2);
    for (source, epoch, stream, block) in dirty {
        storage
            .rebuild_repository_history_sequence_summary_block(&source, epoch, &stream, block)
            .unwrap();
    }
    assert_eq!(
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap(),
        blocks
    );
    // An older binary can overwrite digest without touching the additive version column.
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE repository_history_sequence_summary_blocks
        SET digest = zeroblob(32), dirty = 0",
            [],
        )
        .unwrap();
    drop(connection);
    assert!(
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap()
            .is_empty()
    );
    for (source, epoch, stream, block) in storage
        .repository_history_dirty_sequence_summary_blocks(16)
        .unwrap()
    {
        storage
            .rebuild_repository_history_sequence_summary_block(&source, epoch, &stream, block)
            .unwrap();
    }
    assert_eq!(
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap(),
        blocks
    );

    let mut tombstone = row(4096, b"");
    tombstone.tombstone = true;
    storage
        .upsert_repository_history_records(&[tombstone])
        .unwrap();
    storage
        .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 1)
        .unwrap();
    storage
        .delete_repository_history_tombstone(&RepositoryHistoryTombstone {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            source_stream: None,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "schema".to_owned(),
            schema_version: 1,
            record_key: b"key".to_vec(),
            prefix: false,
        })
        .unwrap();
    assert!(
        storage
            .repository_history_dirty_sequence_summary_blocks(16)
            .unwrap()
            .is_empty()
    );

    let mut changed = row(0, b"zero");
    changed.aggregate_start_unix_seconds = Some(99);
    storage
        .upsert_repository_history_records(&[changed])
        .unwrap();
    assert_eq!(
        storage
            .repository_history_dirty_sequence_summary_blocks(16)
            .unwrap(),
        vec![("source".to_owned(), 1, "runtime".to_owned(), 0)]
    );

    storage
        .delete_repository_history_for_tombstone(&RepositoryHistoryTombstone {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            source_stream: None,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "schema".to_owned(),
            schema_version: 1,
            record_key: b"key".to_vec(),
            prefix: false,
        })
        .unwrap();
    let dirty = storage
        .repository_history_dirty_sequence_summary_blocks(16)
        .unwrap();
    assert_eq!(dirty.len(), 1);
    for (_, epoch, stream, block) in dirty {
        storage
            .rebuild_repository_history_sequence_summary_block("source", epoch, &stream, block)
            .unwrap();
    }
    assert!(
        storage
            .repository_history_sequence_summary_blocks()
            .unwrap()
            .is_empty()
    );
}

fn summary_row(sequence: u64, payload: &[u8]) -> RepositoryHistoryRecordRow {
    RepositoryHistoryRecordRow {
        source_node_id: "source".to_owned(),
        source_epoch: 1,
        stream: "runtime".to_owned(),
        sequence,
        subject_node_id: "subject".to_owned(),
        observer_node_id: "observer".to_owned(),
        schema_id: "runtime.v1".to_owned(),
        schema_version: 1,
        record_key: sequence.to_be_bytes().to_vec(),
        tombstone: false,
        observed_start_unix_seconds: sequence,
        observed_end_unix_seconds: sequence,
        received_at_unix_seconds: 11,
        aggregate_complete: Some(true),
        aggregate_start_unix_seconds: Some(sequence),
        aggregate_end_unix_seconds: Some(sequence),
        payload: payload.to_vec(),
    }
}

fn rebuild_first_block(storage: &HistoryStorage) {
    storage
        .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 0)
        .unwrap();
}

fn first_digest(storage: &HistoryStorage) -> Vec<u8> {
    storage
        .repository_history_sequence_summary_blocks()
        .unwrap()
        .into_iter()
        .next()
        .expect("one summary block")
        .digest
        .to_vec()
}

#[test]
fn incremental_append_digest_equals_full_rebuild() {
    let incremental = tempfile::tempdir().unwrap();
    let full = tempfile::tempdir().unwrap();
    let incremental = HistoryStorage::open(incremental.path());
    incremental
        .upsert_repository_history_records(&[summary_row(1, b"first")])
        .unwrap();
    rebuild_first_block(&incremental);
    incremental
        .upsert_repository_history_records(&[summary_row(2, b"second")])
        .unwrap();
    rebuild_first_block(&incremental);

    let full = HistoryStorage::open(full.path());
    full.upsert_repository_history_records(&[summary_row(1, b"first"), summary_row(2, b"second")])
        .unwrap();
    rebuild_first_block(&full);

    assert_eq!(first_digest(&incremental), first_digest(&full));
}

#[test]
fn in_place_update_forces_full_rebuild_digest() {
    let incremental = tempfile::tempdir().unwrap();
    let full = tempfile::tempdir().unwrap();
    let incremental = HistoryStorage::open(incremental.path());
    incremental
        .upsert_repository_history_records(&[summary_row(1, b"before")])
        .unwrap();
    rebuild_first_block(&incremental);
    incremental
        .upsert_repository_history_records(&[summary_row(1, b"after")])
        .unwrap();
    rebuild_first_block(&incremental);

    let full = HistoryStorage::open(full.path());
    full.upsert_repository_history_records(&[summary_row(1, b"after")])
        .unwrap();
    rebuild_first_block(&full);

    assert_eq!(first_digest(&incremental), first_digest(&full));
}

#[test]
fn late_insert_forces_full_rebuild_digest() {
    let incremental = tempfile::tempdir().unwrap();
    let full = tempfile::tempdir().unwrap();
    let incremental = HistoryStorage::open(incremental.path());
    incremental
        .upsert_repository_history_records(&[summary_row(10, b"later")])
        .unwrap();
    rebuild_first_block(&incremental);
    incremental
        .upsert_repository_history_records(&[summary_row(5, b"earlier")])
        .unwrap();
    rebuild_first_block(&incremental);

    let full = HistoryStorage::open(full.path());
    full.upsert_repository_history_records(&[
        summary_row(5, b"earlier"),
        summary_row(10, b"later"),
    ])
    .unwrap();
    rebuild_first_block(&full);

    assert_eq!(first_digest(&incremental), first_digest(&full));
}

#[test]
fn dirty_blocks_are_served_oldest_first_across_sources() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    for source in ["source-a", "source-b"] {
        let mut row = summary_row(1, b"first");
        row.source_node_id = source.to_owned();
        storage.upsert_repository_history_records(&[row]).unwrap();
        storage
            .rebuild_repository_history_sequence_summary_block(source, 1, "runtime", 0)
            .unwrap();
    }
    for source in ["source-a", "source-b"] {
        let mut row = summary_row(2, b"second");
        row.source_node_id = source.to_owned();
        storage.upsert_repository_history_records(&[row]).unwrap();
    }
    drop(storage);

    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE repository_history_sequence_summary_blocks SET dirty_at = 100
              WHERE source_node_id = 'source-a'",
            [],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE repository_history_sequence_summary_blocks SET dirty_at = 50
              WHERE source_node_id = 'source-b'",
            [],
        )
        .unwrap();
    drop(connection);

    let storage = HistoryStorage::open(temporary.path());
    let dirty = storage
        .repository_history_dirty_sequence_summary_blocks(1)
        .unwrap();
    assert_eq!(dirty[0].0, "source-b");
}

#[test]
fn dirty_flags_remain_readable_by_predecessor_binaries() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    storage
        .upsert_repository_history_records(&[summary_row(1, b"first")])
        .unwrap();
    rebuild_first_block(&storage);

    storage
        .upsert_repository_history_records(&[summary_row(2, b"second")])
        .unwrap();
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3")).unwrap();
    let (dirty, append_only): (i64, i64) = connection
        .query_row(
            "SELECT dirty, append_only FROM repository_history_sequence_summary_blocks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((dirty, append_only), (1, 1));

    storage
        .upsert_repository_history_records(&[summary_row(1, b"updated")])
        .unwrap();
    let (dirty, append_only): (i64, i64) = connection
        .query_row(
            "SELECT dirty, append_only FROM repository_history_sequence_summary_blocks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((dirty, append_only), (1, 0));
}

#[test]
fn active_sequence_summary_tail_uses_min_age_throttle() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    storage
        .upsert_repository_history_records(&[RepositoryHistoryRecordRow {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence: 1,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "schema".to_owned(),
            schema_version: 1,
            record_key: b"key".to_vec(),
            tombstone: false,
            observed_start_unix_seconds: 10,
            observed_end_unix_seconds: 10,
            received_at_unix_seconds: 10,
            aggregate_complete: Some(true),
            aggregate_start_unix_seconds: Some(10),
            aggregate_end_unix_seconds: Some(10),
            payload: b"payload".to_vec(),
        }])
        .unwrap();
    storage
        .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 0)
        .unwrap();
    storage
        .upsert_repository_history_records(&[RepositoryHistoryRecordRow {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence: 2,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "schema".to_owned(),
            schema_version: 1,
            record_key: b"key2".to_vec(),
            tombstone: false,
            observed_start_unix_seconds: 11,
            observed_end_unix_seconds: 11,
            received_at_unix_seconds: 11,
            aggregate_complete: Some(true),
            aggregate_start_unix_seconds: Some(11),
            aggregate_end_unix_seconds: Some(11),
            payload: b"payload2".to_vec(),
        }])
        .unwrap();
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3"))
        .expect("history database");
    connection
        .execute(
            "UPDATE repository_history_sequence_summary_blocks
                SET dirty_at = unixepoch() - 120",
            [],
        )
        .expect("age the tail anchor");
    drop(connection);
    let mut third = RepositoryHistoryRecordRow {
        source_node_id: "source".to_owned(),
        source_epoch: 1,
        stream: "runtime".to_owned(),
        sequence: 3,
        subject_node_id: "subject".to_owned(),
        observer_node_id: "observer".to_owned(),
        schema_id: "schema".to_owned(),
        schema_version: 1,
        record_key: b"key3".to_vec(),
        tombstone: false,
        observed_start_unix_seconds: 12,
        observed_end_unix_seconds: 12,
        received_at_unix_seconds: 12,
        aggregate_complete: Some(true),
        aggregate_start_unix_seconds: Some(12),
        aggregate_end_unix_seconds: Some(12),
        payload: b"payload3".to_vec(),
    };
    storage
        .upsert_repository_history_records(&[third.clone()])
        .unwrap();
    assert_eq!(
        storage
            .repository_history_rebuildable_sequence_summary_blocks(32, 60)
            .unwrap()
            .len(),
        1,
        "a second append must not reset the tail throttle"
    );
    assert!(
        storage
            .repository_history_rebuildable_sequence_summary_blocks(32, 600)
            .unwrap()
            .is_empty()
    );
    third.sequence = 0;
    third.record_key = b"late".to_vec();
    storage.upsert_repository_history_records(&[third]).unwrap();
    assert_eq!(
        storage
            .repository_history_rebuildable_sequence_summary_blocks(32, 3600)
            .unwrap()
            .len(),
        1,
        "a late sequence must rebuild immediately"
    );
    assert_eq!(
        storage
            .repository_history_rebuildable_sequence_summary_blocks(32, 0)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn invalid_sequence_summary_digest_is_immediately_rebuildable() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    storage
        .upsert_repository_history_records(&[RepositoryHistoryRecordRow {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence: 1,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "schema".to_owned(),
            schema_version: 1,
            record_key: b"key".to_vec(),
            tombstone: false,
            observed_start_unix_seconds: 10,
            observed_end_unix_seconds: 10,
            received_at_unix_seconds: 10,
            aggregate_complete: Some(true),
            aggregate_start_unix_seconds: Some(10),
            aggregate_end_unix_seconds: Some(10),
            payload: b"payload".to_vec(),
        }])
        .unwrap();
    storage
        .rebuild_repository_history_sequence_summary_block("source", 1, "runtime", 0)
        .unwrap();
    let connection = rusqlite::Connection::open(temporary.path().join("history.sqlite3"))
        .expect("history database");
    connection
        .execute(
            "UPDATE repository_history_sequence_summary_blocks
                SET digest = zeroblob(32), digest_version = 2, dirty = 0",
            [],
        )
        .unwrap();
    drop(connection);
    assert_eq!(
        storage
            .repository_history_rebuildable_sequence_summary_blocks(32, 3600)
            .unwrap()
            .len(),
        1
    );
}
