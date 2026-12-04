use super::super::{StoredRecord, tests::load};

#[test]
fn sequence_summary_completes_each_bounded_rebuild_under_continuous_writes() {
    let temporary = tempfile::tempdir().unwrap();
    let mut runtime = load(temporary.path());
    runtime.snapshot.external_history = true;
    runtime.snapshot.legacy_segment_cursor_index_complete = true;
    // Finish the empty migration, then write before every maintenance tick. There is never
    // an idle tick that could publish completion on behalf of the preceding rebuild.
    for _ in 0..2 {
        runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap();
    }
    for sequence in 0..4 {
        let row = StoredRecord {
            observed_at_unix_seconds: sequence,
            received_at_unix_seconds: sequence + 1,
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "runtime.v1".to_owned(),
            schema_version: 1,
            record_key: sequence.to_be_bytes().to_vec(),
            payload: b"retained".to_vec(),
            tombstone: false,
        };
        runtime
            .storage
            .upsert_repository_history_records(&[row.sqlite_row().unwrap()])
            .unwrap();
        runtime.update_partition_summary_for_record(&row).unwrap();
        let before = runtime
            .replication_summary_for_version(None, true, Some(3))
            .unwrap();
        assert!(
            before.summary_version != 3,
            "dirty v3 metadata must not be published"
        );
        assert!(
            runtime
                .advance_sequence_summary_block_rebuild_page()
                .unwrap()
        );
        let summary = runtime
            .replication_summary_for_version(None, true, Some(3))
            .unwrap();
        assert_eq!(summary.summary_version, 3);
        assert!(summary.partitions_included);
        assert_eq!(summary.sequence_blocks[0].record_count, sequence + 1);
        drop(runtime);
        runtime = load(temporary.path());
        assert!(runtime.sequence_summary_blocks_ready());
    }
}

#[test]
fn sequence_summary_waits_for_all_blocks_across_the_page_limit() {
    let temporary = tempfile::tempdir().unwrap();
    let mut runtime = load(temporary.path());
    runtime.snapshot.external_history = true;
    runtime.snapshot.legacy_segment_cursor_index_complete = true;
    runtime.snapshot.sequence_summary_migration_complete = true;
    let rows = (0..17_u64)
        .map(|block| {
            StoredRecord {
                observed_at_unix_seconds: block,
                received_at_unix_seconds: block + 1,
                source_node_id: "source".to_owned(),
                source_epoch: 1,
                stream: "runtime".to_owned(),
                sequence: block * 4096,
                subject_node_id: "subject".to_owned(),
                observer_node_id: "observer".to_owned(),
                schema_id: "runtime.v1".to_owned(),
                schema_version: 1,
                record_key: block.to_be_bytes().to_vec(),
                payload: b"retained".to_vec(),
                tombstone: false,
            }
            .sqlite_row()
            .unwrap()
        })
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .unwrap();
    assert!(
        !runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap()
    );
    assert_eq!(
        runtime
            .replication_summary_for_version(None, true, Some(3))
            .unwrap()
            .summary_version,
        1
    );
    assert!(
        runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap()
    );
    let summary = runtime
        .replication_summary_for_version(None, true, Some(3))
        .unwrap();
    assert_eq!(summary.summary_version, 3);
    assert!(summary.partitions_included);
    assert_eq!(summary.sequence_blocks.len(), 17);
}

#[test]
fn sequence_summary_migration_survives_late_writes_and_restart() {
    let temporary = tempfile::tempdir().unwrap();
    let mut runtime = load(temporary.path());
    runtime.snapshot.external_history = true;
    runtime.snapshot.legacy_segment_cursor_index_complete = true;
    let rows = (0..5000)
        .map(|sequence| StoredRecord {
            observed_at_unix_seconds: sequence,
            received_at_unix_seconds: sequence + 1,
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "runtime.v1".to_owned(),
            schema_version: 1,
            record_key: sequence.to_be_bytes().to_vec(),
            payload: b"retained".to_vec(),
            tombstone: false,
        })
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(
            &rows
                .iter()
                .map(|row| row.sqlite_row().unwrap())
                .collect::<Vec<_>>(),
        )
        .unwrap();
    runtime
        .advance_sequence_summary_block_rebuild_page()
        .unwrap();
    let cursor = runtime.snapshot.sequence_summary_migration_cursor.clone();
    assert_eq!(cursor.as_ref().unwrap().sequence, 4095);
    runtime.snapshot.partition_summary_cursor = cursor.clone();
    let mut late = rows[0].clone();
    late.payload = b"late correction".to_vec();
    runtime
        .storage
        .upsert_repository_history_records(&[late.sqlite_row().unwrap()])
        .unwrap();
    runtime.update_partition_summary_for_record(&late).unwrap();
    assert_eq!(
        serde_json::to_value(&runtime.snapshot.sequence_summary_migration_cursor).unwrap(),
        serde_json::to_value(&cursor).unwrap()
    );
    runtime.persist_control_state().unwrap();
    drop(runtime);
    let mut runtime = load(temporary.path());
    assert_eq!(
        serde_json::to_value(&runtime.snapshot.sequence_summary_migration_cursor).unwrap(),
        serde_json::to_value(&cursor).unwrap()
    );
    for _ in 0..4 {
        runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap();
    }
    assert!(runtime.sequence_summary_blocks_ready());
    assert!(runtime.partition_summaries_ready());
    let summary = runtime.replication_summary_after(None, true).unwrap();
    assert_eq!(summary.summary_version, 3);
    assert!(summary.partitions_included);
    let mut unknown = summary.clone();
    unknown.summary_version = 4;
    assert!(!runtime.retained_summary_available(&unknown));
    for requested in [None, Some(1), Some(2), Some(4)] {
        let legacy = runtime
            .replication_summary_for_version(None, true, requested)
            .unwrap();
        assert_eq!(legacy.summary_version, 1);
        assert!(legacy.sequence_blocks.is_empty());
        assert!(legacy.partitions_included);
    }
    assert_eq!(
        summary
            .sequence_blocks
            .iter()
            .map(|block| block.record_count)
            .sum::<u64>(),
        5000
    );
    runtime.mark_history_truncated().unwrap();
    let summary = runtime.replication_summary_after(None, true).unwrap();
    assert!(!runtime.requires_repair(&summary, true).unwrap());
    assert!(!runtime.requires_retained_repair(&summary).unwrap());
    assert!(runtime.retained_partitions_converged(&summary).unwrap());
    assert!(runtime.history_is_truncated());
}

#[test]
fn background_summary_slice_leaves_other_blocks_for_live_delivery_turns() {
    let temporary = tempfile::tempdir().unwrap();
    let mut runtime = load(temporary.path());
    runtime.snapshot.external_history = true;
    runtime.snapshot.legacy_segment_cursor_index_complete = true;
    runtime.snapshot.sequence_summary_migration_complete = true;
    let rows = (0..17_u64)
        .map(|block| {
            StoredRecord {
                observed_at_unix_seconds: block,
                received_at_unix_seconds: block + 1,
                source_node_id: "source".to_owned(),
                source_epoch: 1,
                stream: "runtime".to_owned(),
                sequence: block * 4096,
                subject_node_id: "subject".to_owned(),
                observer_node_id: "observer".to_owned(),
                schema_id: "runtime.v1".to_owned(),
                schema_version: 1,
                record_key: block.to_be_bytes().to_vec(),
                payload: b"retained".to_vec(),
                tombstone: false,
            }
            .sqlite_row()
            .unwrap()
        })
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .unwrap();
    assert!(
        !runtime
            .advance_sequence_summary_block_rebuild_slice(0)
            .unwrap()
    );
    assert_eq!(
        runtime
            .storage
            .repository_history_dirty_sequence_summary_blocks(32)
            .unwrap()
            .len(),
        17
    );
    runtime.prepare_for_replication(0).unwrap();
    assert_eq!(
        runtime
            .storage
            .repository_history_dirty_sequence_summary_blocks(32)
            .unwrap()
            .len(),
        16
    );
    assert_eq!(
        runtime
            .replication_summary_for_version(None, true, Some(3))
            .unwrap()
            .summary_version,
        1
    );
    drop(runtime);
    let mut runtime = load(temporary.path());
    assert!(
        !runtime
            .advance_sequence_summary_block_rebuild_slice(1)
            .unwrap()
    );
    assert_eq!(
        runtime
            .storage
            .repository_history_dirty_sequence_summary_blocks(32)
            .unwrap()
            .len(),
        15
    );
    assert!(
        runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap()
    );
    assert_eq!(
        runtime
            .replication_summary_for_version(None, true, Some(3))
            .unwrap()
            .summary_version,
        3
    );
}

#[test]
fn sequence_summary_publishes_more_than_the_legacy_block_limit() {
    let temporary = tempfile::tempdir().unwrap();
    let mut runtime = load(temporary.path());
    runtime.snapshot.external_history = true;
    runtime.snapshot.legacy_segment_cursor_index_complete = true;
    runtime.snapshot.sequence_summary_migration_complete = true;
    let rows = (0..1100_u64)
        .map(|block| StoredRecord {
            observed_at_unix_seconds: block,
            received_at_unix_seconds: block + 1,
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            sequence: block * 4096,
            subject_node_id: "subject".to_owned(),
            observer_node_id: "observer".to_owned(),
            schema_id: "runtime.v1".to_owned(),
            schema_version: 1,
            record_key: block.to_be_bytes().to_vec(),
            payload: b"retained".to_vec(),
            tombstone: false,
        })
        .map(|record| record.sqlite_row().unwrap())
        .collect::<Vec<_>>();
    runtime
        .storage
        .upsert_repository_history_records(&rows)
        .unwrap();
    for _ in 0..200 {
        if runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap()
        {
            break;
        }
    }
    assert!(runtime.sequence_summary_blocks_ready());
    let summary = runtime
        .replication_summary_for_version(None, true, Some(3))
        .unwrap();
    assert_eq!(summary.summary_version, 3);
    assert!(summary.partitions_included);
    assert_eq!(summary.sequence_blocks.len(), 1100);
}

#[test]
fn production_tail_min_age_defers_active_tail_rebuild() {
    let temporary = tempfile::tempdir().unwrap();
    let mut runtime = load(temporary.path());
    runtime.snapshot.external_history = true;
    runtime.snapshot.legacy_segment_cursor_index_complete = true;
    for _ in 0..2 {
        runtime
            .advance_sequence_summary_block_rebuild_page()
            .unwrap();
    }
    let row = |sequence: u64| StoredRecord {
        observed_at_unix_seconds: sequence,
        received_at_unix_seconds: sequence + 1,
        source_node_id: "source".to_owned(),
        source_epoch: 1,
        stream: "runtime".to_owned(),
        sequence,
        subject_node_id: "subject".to_owned(),
        observer_node_id: "observer".to_owned(),
        schema_id: "runtime.v1".to_owned(),
        schema_version: 1,
        record_key: sequence.to_be_bytes().to_vec(),
        payload: b"retained".to_vec(),
        tombstone: false,
    };
    runtime
        .storage
        .upsert_repository_history_records(&[row(0).sqlite_row().unwrap()])
        .unwrap();
    runtime.scheduling.sequence_summary_tail_min_age_override = Some(0);
    assert!(
        runtime
            .advance_sequence_summary_block_rebuild_slice(1)
            .unwrap()
    );
    runtime
        .storage
        .upsert_repository_history_records(&[row(1).sqlite_row().unwrap()])
        .unwrap();
    runtime.scheduling.sequence_summary_tail_min_age_override = Some(60);
    assert!(
        runtime
            .advance_sequence_summary_block_rebuild_slice(1)
            .unwrap()
    );
    assert!(!runtime.snapshot.sequence_summary_blocks_complete);
    runtime.scheduling.sequence_summary_tail_min_age_override = Some(0);
    assert!(
        runtime
            .advance_sequence_summary_block_rebuild_slice(1)
            .unwrap()
    );
    assert!(runtime.snapshot.sequence_summary_blocks_complete);
}
