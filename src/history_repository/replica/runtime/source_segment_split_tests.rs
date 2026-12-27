use super::*;
use crate::history_sync::{SignedSegment, SyncRecord};
use crate::state::history_repository::identity::{
    Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey,
};
use ed25519_dalek::SigningKey;

fn segment_split_identity() -> RepositoryNodeIdentity {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity")
}

fn segment_split_runtime(path: &std::path::Path) -> RepositoryReplicaRuntime {
    RepositoryReplicaRuntime::load(crate::state::history_repository::HistoryStorage::open(path))
        .expect("runtime")
}

fn uptime_record(index: usize, payload_len: usize) -> SyncRecord {
    SyncRecord::new(
        "node-a",
        "node-a",
        crate::uptime_monitor::UPTIME_HISTORY_SCHEMA,
        1,
        format!("observation:{index}").into_bytes(),
        vec![b'x'; payload_len],
        false,
    )
}

#[test]
fn uptime_capture_splits_segments_at_the_canonical_limit() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = segment_split_identity();
    let mut runtime = segment_split_runtime(temporary.path());

    let records = (0..512)
        .map(|index| uptime_record(index, 440))
        .collect::<Vec<_>>();
    let segments = runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            records,
            100,
            &["repo-a".to_owned()],
        )
        .expect("uptime capture above the canonical limit must split instead of failing");
    assert!(
        segments.len() >= 2,
        "the batch must split into multiple segments"
    );
    let mut expected_sequence = 0_u64;
    for segment in &segments {
        let canonical = SignedSegment::from_wire(&segment.wire)
            .expect("decode segment")
            .canonical()
            .clone();
        assert_eq!(
            canonical.first_cursor().stream(),
            crate::uptime_monitor::UPTIME_HISTORY_STREAM
        );
        assert_eq!(canonical.first_cursor().sequence(), expected_sequence);
        expected_sequence += canonical.records().len() as u64;
        assert_eq!(canonical.last_cursor().sequence() + 1, expected_sequence);
        assert!(
            canonical.canonical_bytes().expect("canonical bytes").len() <= 192 * 1024,
            "each segment must stay within the canonical segment limit"
        );
    }
    assert_eq!(expected_sequence, 512);
    let stream = runtime
        .snapshot
        .local_source
        .streams
        .get(crate::uptime_monitor::UPTIME_HISTORY_STREAM)
        .expect("uptime stream");
    assert_eq!(stream.next_sequence, 512);
    let summary = runtime
        .storage
        .source_delivery_journal_summary()
        .expect("journal summary");
    assert_eq!(summary.pending_segments as usize, segments.len());
}

#[test]
fn source_capture_splits_batches_above_the_record_limit() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = segment_split_identity();
    let mut runtime = segment_split_runtime(temporary.path());

    let records = (0..1_100)
        .map(|index| uptime_record(index, 8))
        .collect::<Vec<_>>();
    let segments = runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            records,
            100,
            &["repo-a".to_owned()],
        )
        .expect("capture above the record limit must split instead of failing");
    assert!(segments.len() >= 2);
    let mut expected_sequence = 0_u64;
    for segment in &segments {
        let canonical = SignedSegment::from_wire(&segment.wire)
            .expect("decode segment")
            .canonical()
            .clone();
        assert!(
            canonical.records().len() <= 1_000,
            "each segment must stay within the record limit"
        );
        assert_eq!(canonical.first_cursor().sequence(), expected_sequence);
        expected_sequence += canonical.records().len() as u64;
        assert_eq!(canonical.last_cursor().sequence() + 1, expected_sequence);
    }
    assert_eq!(expected_sequence, 1_100);
    let stream = runtime
        .snapshot
        .local_source
        .streams
        .get(crate::uptime_monitor::UPTIME_HISTORY_STREAM)
        .expect("uptime stream");
    assert_eq!(stream.next_sequence, 1_100);
}
