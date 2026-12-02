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
