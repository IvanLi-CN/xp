use super::*;
use crate::history_sync::{CanonicalSegment, Cursor, SignedSegment, SyncRecord};
use crate::state::history_repository::identity::{
    Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey,
};
use ed25519_dalek::SigningKey;

fn repair_gap_identity() -> RepositoryNodeIdentity {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("public key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity")
}

fn repair_gap_runtime(path: &std::path::Path) -> RepositoryReplicaRuntime {
    RepositoryReplicaRuntime::load(crate::state::history_repository::HistoryStorage::open(path))
        .expect("runtime")
}

fn repair_gap_record(schema_id: &str, key: &[u8]) -> SyncRecord {
    SyncRecord::new(
        "node-a",
        "node-a",
        schema_id,
        1,
        key.to_vec(),
        b"sample".to_vec(),
        false,
    )
}

fn seed_abandoned_epoch(
    runtime: &mut RepositoryReplicaRuntime,
    signing_key: &SigningKey,
    source_identity: &RepositoryNodeIdentity,
    abandoned_epoch: u64,
) {
    let seeded = CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", abandoned_epoch, "runtime", 0).expect("cursor"),
        vec![repair_gap_record("runtime.v1", b"runtime:abandoned")],
        None,
        10,
        11,
    )
    .expect("segment")
    .sign(signing_key)
    .expect("signature");
    runtime
        .receive_wire(
            "cluster-a",
            source_identity,
            &seeded.wire_bytes().expect("wire"),
            11,
        )
        .expect("seed receiver chain at the abandoned epoch");
}

#[test]
fn fresh_epoch_page_with_multiple_segments_does_not_declare_a_repair_gap() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = repair_gap_identity();
    let mut runtime = repair_gap_runtime(temporary.path());

    let abandoned_epoch = 7;
    seed_abandoned_epoch(
        &mut runtime,
        &signing_key,
        &source_identity,
        abandoned_epoch,
    );

    runtime.snapshot.local_source.epoch = abandoned_epoch + 1;
    for key in [b"runtime:first".as_slice(), b"runtime:second".as_slice()] {
        runtime
            .queue_local_source_segment(
                "cluster-a",
                source_identity.clone(),
                &signing_key,
                vec![repair_gap_record("runtime.v1", key)],
                100,
            )
            .expect("queue source segment")
            .expect("pending source segment");
    }
    let page = runtime.local_source_pending_segments_page();
    assert_eq!(
        page.len(),
        2,
        "the page must hold two segments of one stream"
    );
    let first = SignedSegment::from_wire(&page[0].wire).expect("signed first segment");
    assert_eq!(first.canonical().first_cursor().stream(), "runtime");
    assert_eq!(
        first.canonical().first_cursor().source_epoch(),
        abandoned_epoch + 1
    );
    assert_eq!(first.canonical().first_cursor().sequence(), 0);
    let receiver = runtime.receiver.as_ref().expect("receiver");
    let abandoned_cursor = Cursor::new("node-a", abandoned_epoch, "runtime", 0).expect("cursor");
    let abandoned_watermark = receiver
        .continuous_watermark(&abandoned_cursor)
        .expect("abandoned watermark")
        .expect("receiver keeps the abandoned epoch progress");
    assert_eq!(abandoned_watermark.source_epoch(), abandoned_epoch);
    assert_eq!(abandoned_watermark.sequence(), 0);
    let fresh_cursor = Cursor::new("node-a", abandoned_epoch + 1, "runtime", 0).expect("cursor");
    assert!(
        receiver
            .continuous_watermark(&fresh_cursor)
            .expect("fresh watermark")
            .is_none(),
        "the receiver must not already hold a watermark for the fresh epoch"
    );

    let repair_gaps = runtime
        .local_source_receiver_repair_gaps(&page, 100)
        .expect("repair gaps");
    assert!(
        repair_gaps.is_empty(),
        "a fresh chain whose page starts at sequence zero must not declare a retention gap"
    );

    let gaps =
        runtime.local_source_gaps_for_segments_with_additional("node-a", &page, &repair_gaps);
    let receipts = runtime
        .receive_wire_batch_from_repository_with_gaps(
            "cluster-a",
            &page,
            &gaps,
            100,
            &["local".to_owned()],
            "local",
        )
        .expect("fresh epoch page must deliver without a permanent gap");
    assert_eq!(receipts.len(), 2);
    assert!(
        runtime
            .snapshot
            .gaps
            .iter()
            .all(|gap| gap.source_epoch != abandoned_epoch + 1 || !gap.permanent),
        "no permanent gap may be recorded for the fresh epoch"
    );
}

#[test]
fn mixed_stream_page_declares_a_repair_gap_only_for_a_stream_starting_after_zero() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = repair_gap_identity();
    let mut runtime = repair_gap_runtime(temporary.path());

    let abandoned_epoch = 7;
    seed_abandoned_epoch(
        &mut runtime,
        &signing_key,
        &source_identity,
        abandoned_epoch,
    );
    runtime.set_local_source_epoch(abandoned_epoch + 1, "node-a");

    let fresh = CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", abandoned_epoch + 1, "runtime", 0).expect("cursor"),
        vec![repair_gap_record("runtime.v1", b"runtime:fresh")],
        None,
        100,
        101,
    )
    .expect("segment")
    .sign(&signing_key)
    .expect("signature");
    let truncated = CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", abandoned_epoch + 1, "path_health", 3).expect("cursor"),
        vec![repair_gap_record("path_health.v1", b"path_health:third")],
        None,
        100,
        101,
    )
    .expect("segment")
    .sign(&signing_key)
    .expect("signature");
    let page = vec![
        RepositoryReplicaSegment {
            identity: source_identity.clone(),
            wire: fresh.wire_bytes().expect("wire"),
        },
        RepositoryReplicaSegment {
            identity: source_identity.clone(),
            wire: truncated.wire_bytes().expect("wire"),
        },
    ];

    let repair_gaps = runtime
        .local_source_receiver_repair_gaps(&page, 100)
        .expect("repair gaps");
    assert_eq!(repair_gaps.len(), 1);
    let gap = &repair_gaps[0];
    assert_eq!(gap.source_node_id, "node-a");
    assert_eq!(gap.source_epoch, abandoned_epoch + 1);
    assert_eq!(gap.stream, "path_health");
    assert_eq!(gap.first_sequence, 0);
    assert_eq!(gap.last_sequence, 2);
    assert!(gap.permanent);
    assert_eq!(gap.reason.as_deref(), Some("source_retention_expired"));
}
