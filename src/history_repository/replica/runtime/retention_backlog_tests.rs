use super::tests::{identity_for, load, record, signing_key};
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

// A delayed segment still inside the minute-retention window is never rewritten by a sweep, so
// it must not mark a late generation or rewind the in-progress cursor. Only a segment below the
// retention cutoff can arrive inside an already compacted bucket.
#[test]
fn delayed_segment_inside_minute_retention_window_does_not_mark_late() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut runtime = load(temporary.path());
    runtime
        .migrate_history_to_sqlite()
        .expect("enable SQLite history");
    let first_observed = 1_000_u64;
    let count = RETENTION_COMPACTION_PAGE_SIZE * 2 + 1;
    let policy = super::super::RepositoryRetentionPolicy::default();
    let now = first_observed
        .saturating_add(u64::try_from(count).expect("count") * 60)
        .saturating_add(policy.minute_retention_seconds())
        .saturating_add(60 * 60);
    let rows = (0..u64::try_from(count).expect("count"))
        .map(|sequence| {
            StoredRecord {
                observed_at_unix_seconds: first_observed.saturating_add(sequence * 60),
                received_at_unix_seconds: now,
                source_node_id: "node-a".to_owned(),
                source_epoch: 7,
                stream: "runtime".to_owned(),
                sequence,
                subject_node_id: "subject-a".to_owned(),
                observer_node_id: "node-a".to_owned(),
                schema_id: "runtime.v1".to_owned(),
                schema_version: 1,
                record_key: format!("delayed-{sequence}").into_bytes(),
                payload: b"sample".to_vec(),
                tombstone: false,
            }
            .sqlite_row()
            .expect("SQLite history row")
        })
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .expect("seed multiple compaction pages");
    runtime.prune_retention(now).expect("compact first page");
    let cursor = runtime
        .snapshot
        .retention_compaction_cursor
        .as_ref()
        .map(|cursor| cursor.observed_start_unix_seconds)
        .expect("cursor");

    let segment = |closed_at: u64, key: &[u8]| {
        crate::history_sync::CanonicalSegment::new(
            "cluster-a",
            crate::history_sync::Cursor::new("node-a", 7, "runtime", 0).expect("cursor"),
            vec![crate::history_sync::SyncRecord::new(
                "subject-a",
                "node-a",
                "runtime.v1",
                1,
                key.to_vec(),
                b"sample".to_vec(),
                false,
            )],
            None,
            closed_at,
            closed_at,
        )
        .expect("segment")
    };

    let delayed_closed_at = now.saturating_sub(18 * 60 * 60);
    runtime.reopen_retention_compaction_for_late_record(
        &segment(delayed_closed_at, b"delayed-record"),
        now,
    );
    assert!(
        !runtime.snapshot.retention.late_dirty,
        "a segment inside the minute-retention window cannot re-enter a compacted bucket"
    );
    assert_eq!(runtime.snapshot.retention.late_generation, 0);
    assert_eq!(
        runtime
            .snapshot
            .retention_compaction_cursor
            .as_ref()
            .map(|cursor| cursor.observed_start_unix_seconds),
        Some(cursor),
        "the in-progress sweep keeps its cursor"
    );

    let late_closed_at = now
        .saturating_sub(policy.minute_retention_seconds())
        .saturating_sub(1);
    runtime
        .reopen_retention_compaction_for_late_record(&segment(late_closed_at, b"late-record"), now);
    assert!(runtime.snapshot.retention.late_dirty);
    assert_eq!(runtime.snapshot.retention.late_generation, 1);
}

// The production receive path must not mark a delayed segment inside the minute-retention
// window as late: the in-progress sweep keeps advancing and can reach the cutoff.
#[test]
fn receive_delayed_in_window_segment_keeps_sweep_progress() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut runtime = load(temporary.path());
    runtime
        .migrate_history_to_sqlite()
        .expect("enable SQLite history");
    let policy = super::super::RepositoryRetentionPolicy::default();
    let first_observed = 1_000_u64;
    let count = RETENTION_COMPACTION_PAGE_SIZE * 2 + 1;
    let now = first_observed
        .saturating_add(u64::try_from(count).expect("count") * 60)
        .saturating_add(policy.minute_retention_seconds())
        .saturating_add(60 * 60);
    let rows = (0..u64::try_from(count).expect("count"))
        .map(|sequence| {
            StoredRecord {
                observed_at_unix_seconds: first_observed.saturating_add(sequence * 60),
                received_at_unix_seconds: now,
                source_node_id: "node-a".to_owned(),
                source_epoch: 7,
                stream: "runtime".to_owned(),
                sequence,
                subject_node_id: "subject-a".to_owned(),
                observer_node_id: "node-a".to_owned(),
                schema_id: "runtime.v1".to_owned(),
                schema_version: 1,
                record_key: format!("seeded-{sequence}").into_bytes(),
                payload: b"sample".to_vec(),
                tombstone: false,
            }
            .sqlite_row()
            .expect("SQLite history row")
        })
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .expect("seed multiple compaction pages");
    runtime
        .prepare_for_replication(now)
        .expect("compact first page");
    let first_cursor = runtime
        .snapshot
        .retention_compaction_cursor
        .as_ref()
        .map(|cursor| cursor.observed_start_unix_seconds)
        .expect("cursor");

    let key = signing_key();
    let delayed_closed_at = now.saturating_sub(18 * 60 * 60);
    let delayed = crate::history_sync::CanonicalSegment::new(
        "cluster-a",
        crate::history_sync::Cursor::new("node-b", 8, "runtime", 0).expect("cursor"),
        vec![record(b"delayed-in-window", false)],
        None,
        delayed_closed_at,
        delayed_closed_at,
    )
    .expect("segment")
    .sign(&key)
    .expect("sign delayed segment");
    runtime
        .receive_wire(
            "cluster-a",
            &identity_for(&key, "node-b"),
            &delayed.wire_bytes().expect("wire"),
            now,
        )
        .expect("receive delayed segment");
    assert!(
        !runtime.snapshot.retention.late_dirty,
        "a delayed segment inside the minute-retention window must not mark a late generation"
    );
    assert_eq!(runtime.snapshot.retention.late_generation, 0);
    let advanced_cursor = runtime
        .snapshot
        .retention_compaction_cursor
        .as_ref()
        .map(|cursor| cursor.observed_start_unix_seconds)
        .expect("sweep keeps its cursor");
    assert!(
        advanced_cursor > first_cursor,
        "the sweep keeps advancing instead of restarting from the beginning"
    );

    let late_closed_at = now
        .saturating_sub(policy.minute_retention_seconds())
        .saturating_sub(1);
    let late = crate::history_sync::CanonicalSegment::new(
        "cluster-a",
        crate::history_sync::Cursor::new("node-c", 9, "runtime", 0).expect("cursor"),
        vec![record(b"late-below-cutoff", false)],
        None,
        late_closed_at,
        late_closed_at,
    )
    .expect("segment")
    .sign(&key)
    .expect("sign late segment");
    runtime
        .receive_wire(
            "cluster-a",
            &identity_for(&key, "node-c"),
            &late.wire_bytes().expect("wire"),
            now,
        )
        .expect("receive late segment");
    assert!(
        runtime.snapshot.retention.late_dirty,
        "a segment below the cutoff must still mark a late generation"
    );
    assert_eq!(runtime.snapshot.retention.late_generation, 1);
}
