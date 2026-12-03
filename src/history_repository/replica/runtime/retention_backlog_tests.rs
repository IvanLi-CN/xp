use super::tests::load;
use super::*;

#[test]
fn retention_backlog_pauses_partition_summary_rebuild() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut runtime = load(temporary.path());
    runtime
        .migrate_history_to_sqlite()
        .expect("enable SQLite history");
    let rows = (0..3_u64)
        .map(|sequence| {
            StoredRecord {
                observed_at_unix_seconds: 1_000 + sequence,
                received_at_unix_seconds: 1_000 + sequence,
                source_node_id: "node-a".to_owned(),
                source_epoch: 7,
                stream: "runtime".to_owned(),
                sequence,
                subject_node_id: "subject-a".to_owned(),
                observer_node_id: "node-a".to_owned(),
                schema_id: "runtime.v1".to_owned(),
                schema_version: 1,
                record_key: sequence.to_be_bytes().to_vec(),
                payload: b"sample".to_vec(),
                tombstone: false,
            }
            .sqlite_row()
            .expect("SQLite row")
        })
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .expect("seed history");
    runtime.reset_partition_summary_cache();
    runtime.retention_backlog_active = true;

    runtime
        .prepare_for_replication(100)
        .expect("backlog maintenance tick");
    assert!(
        runtime.snapshot.partition_summary_cursor.is_none(),
        "a retention backlog must not advance the summary rebuild"
    );
    assert!(!runtime.snapshot.partition_summaries_complete);

    runtime
        .prepare_for_replication_with_rebuild_pages(100, 16)
        .expect("rebuild maintenance tick");
    assert!(runtime.snapshot.partition_summaries_complete);
}

// A durable cursor must recreate the barrier even though the process-local flag starts false.
#[test]
fn durable_retention_cursor_keeps_partition_rebuild_paused_until_drain() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut runtime = load(temporary.path());
    runtime
        .migrate_history_to_sqlite()
        .expect("enable SQLite history");
    let count = RETENTION_COMPACTION_PAGE_SIZE * 2;
    let rows = (0..u64::try_from(count).expect("count"))
        .map(|sequence| StoredRecord {
            observed_at_unix_seconds: 1_000,
            received_at_unix_seconds: 1_000,
            source_node_id: "node-a".to_owned(),
            source_epoch: 7,
            stream: "runtime".to_owned(),
            sequence,
            subject_node_id: "subject-a".to_owned(),
            observer_node_id: "node-a".to_owned(),
            schema_id: "runtime.v1".to_owned(),
            schema_version: 1,
            record_key: sequence.to_be_bytes().to_vec(),
            payload: b"sample".to_vec(),
            tombstone: false,
        })
        .map(|record| record.sqlite_row().expect("SQLite row"))
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .expect("seed history");
    runtime.reset_partition_summary_cache();
    runtime.snapshot.retention_compaction_cursor = Some(RetentionCompactionCursor {
        observed_start_unix_seconds: 0,
        source_node_id: String::new(),
        source_epoch: 0,
        stream: String::new(),
        sequence: 0,
    });
    runtime.retention_backlog_active = false;
    let now = 1_000 + 3 * 24 * 60 * 60 + 60 * 60;

    runtime
        .prepare_for_replication_with_rebuild_pages(now, 16)
        .expect("first retention page");
    assert!(runtime.snapshot.retention_compaction_cursor.is_some());
    assert!(runtime.snapshot.partition_summary_cursor.is_none());
    assert!(!runtime.snapshot.partition_summaries_complete);

    for _ in 0..4 {
        runtime
            .prepare_for_replication_with_rebuild_pages(now, 16)
            .expect("retention drain");
    }
    assert!(runtime.snapshot.retention_compaction_cursor.is_none());
    assert!(runtime.snapshot.partition_summaries_complete);
}

#[test]
fn late_dirty_requires_one_follow_up_full_sweep() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut runtime = load(temporary.path());
    runtime.migrate_history_to_sqlite().expect("SQLite history");
    let rows = (0..3_u64)
        .map(|sequence| StoredRecord {
            observed_at_unix_seconds: 1_000,
            received_at_unix_seconds: 1_000,
            source_node_id: "node-a".to_owned(),
            source_epoch: 7,
            stream: "runtime".to_owned(),
            sequence,
            subject_node_id: "subject-a".to_owned(),
            observer_node_id: "node-a".to_owned(),
            schema_id: "runtime.v1".to_owned(),
            schema_version: 1,
            record_key: sequence.to_be_bytes().to_vec(),
            payload: b"sample".to_vec(),
            tombstone: false,
        })
        .map(|record| record.sqlite_row().expect("SQLite row"))
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .expect("seed history");
    let now = 1_000 + 3 * 24 * 60 * 60 + 60 * 60;
    runtime.snapshot.retention_compaction_cursor = Some(RetentionCompactionCursor {
        observed_start_unix_seconds: now,
        source_node_id: "zzz".to_owned(),
        source_epoch: 1,
        stream: "zzz".to_owned(),
        sequence: 0,
    });
    runtime.snapshot.retention.late_dirty = true;
    runtime.snapshot.retention.late_generation = 1;

    for _ in 0..4 {
        runtime.prune_retention(now).expect("follow-up sweep");
        if runtime.snapshot.retention_compaction_cursor.is_none() {
            break;
        }
    }
    assert!(runtime.snapshot.retention_compaction_cursor.is_none());
    assert!(!runtime.snapshot.retention.late_dirty);
    assert!(!runtime.retention_backlog_active);
}
