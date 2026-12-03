use super::*;

#[test]
fn retention_compaction_page_is_bounded_by_payload_bytes() {
    let temporary = tempfile::tempdir().unwrap();
    let storage = HistoryStorage::open(temporary.path());
    let payload = (0..1024 * 1024_usize)
        .map(|index| (index.wrapping_mul(31) % 251) as u8)
        .collect::<Vec<_>>();
    let rows = (0..10_u64)
        .map(|sequence| RepositoryHistoryRecordRow {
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
            received_at_unix_seconds: sequence,
            aggregate_complete: None,
            aggregate_start_unix_seconds: None,
            aggregate_end_unix_seconds: None,
            payload: payload.clone(),
        })
        .collect::<Vec<_>>();
    storage.upsert_repository_history_records(&rows).unwrap();
    let (page, truncated) = storage
        .repository_history_records_for_compaction_bounded(100, None, 10, 2 * 1024 * 1024)
        .unwrap();
    assert!(truncated);
    assert_eq!(page.len(), 2);
    assert!(page.iter().map(|row| row.payload.len()).sum::<usize>() <= 2 * 1024 * 1024);
}
