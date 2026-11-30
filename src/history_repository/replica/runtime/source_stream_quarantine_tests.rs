use super::*;
use crate::state::history_repository::{
    HistoryStorage,
    identity::{Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey},
    replica::RepositoryReplicaSegment,
};
use ed25519_dalek::SigningKey;

pub(super) fn identity() -> RepositoryNodeIdentity {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from("node-a".to_owned()).expect("node id"),
        Ed25519PublicKey::from_bytes(signing_key.verifying_key().to_bytes()).expect("signing key"),
        X25519PublicKey::from_bytes([12; 32]).expect("relay key"),
    )
    .expect("identity")
}

pub(super) fn load(path: &std::path::Path) -> RepositoryReplicaRuntime {
    RepositoryReplicaRuntime::load(HistoryStorage::open(path)).expect("runtime")
}

pub(super) fn runtime_record(key: &[u8]) -> SyncRecord {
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

pub(super) fn traffic_record(key: &[u8]) -> SyncRecord {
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

pub(super) fn quarantine(stream: &str, epoch: u64) -> crate::history_sync::StreamQuarantine {
    crate::history_sync::StreamQuarantine {
        source_node_id: "node-a".to_owned(),
        stream: stream.to_owned(),
        quarantined_epoch: epoch,
        receiver_watermark: 0,
        next_epoch: epoch.saturating_add(1),
    }
}

/// Rebuild the signed wire the source would emit for one stream at its current cursor.
pub(super) fn source_segment(
    signing_key: &SigningKey,
    epoch: u64,
    stream: &str,
    sequence: u64,
    previous: Option<[u8; 32]>,
    payload: &[u8],
) -> Vec<u8> {
    let schema = if stream == "traffic" {
        "traffic.v1"
    } else {
        "runtime.v1"
    };
    CanonicalSegment::new(
        "cluster-a",
        Cursor::new("node-a", epoch, stream, sequence).expect("cursor"),
        vec![SyncRecord::new(
            "node-a",
            "node-a",
            schema,
            1,
            payload.to_vec(),
            b"sample".to_vec(),
            false,
        )],
        previous,
        100,
        100,
    )
    .expect("segment")
    .sign(signing_key)
    .expect("signed")
    .wire_bytes()
    .expect("wire")
}

#[test]
fn quarantine_stops_capture_and_excludes_pending_rows_for_that_stream() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity.clone(),
            &signing_key,
            vec![runtime_record(b"runtime:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue runtime");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![
                runtime_record(b"runtime:second"),
                traffic_record(b"traffic:first"),
            ],
            101,
            &["repo-a".to_owned()],
        )
        .expect("queue after quarantine");

    assert_eq!(
        runtime.local_source_next_sequence("runtime"),
        Some(1),
        "quarantined stream must not capture new records"
    );
    assert_eq!(runtime.local_source_next_sequence("traffic"), Some(1));
    assert_eq!(runtime.local_source_next_sequence("traffic"), Some(1));

    let page = runtime.local_source_pending_segments_page();
    assert!(
        page.iter().all(|segment| {
            let cursor = SignedSegment::from_wire(&segment.wire)
                .expect("decode")
                .canonical()
                .first_cursor()
                .stream()
                .to_owned();
            cursor != "runtime"
        }),
        "a quarantined stream must not be selected for delivery"
    );
    assert!(page.iter().any(|segment| {
        SignedSegment::from_wire(&segment.wire)
            .expect("decode")
            .canonical()
            .first_cursor()
            .stream()
            == "traffic"
    }));
}

#[test]
fn quarantined_stream_reset_requires_the_previewed_fingerprint() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity.clone(),
            &signing_key,
            vec![runtime_record(b"runtime:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue runtime");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");

    let preview = runtime
        .source_stream_reset_preview("runtime")
        .expect("preview");
    assert_eq!(preview.abandoned_epoch, epoch);
    assert_eq!(preview.next_epoch, epoch + 1);
    assert_eq!(preview.journal_pending_segments, 1);

    assert!(
        runtime
            .apply_local_source_stream_reset("runtime", "not-the-fingerprint")
            .is_err(),
        "a stale or guessed fingerprint must not delete the abandoned rows"
    );
    assert!(runtime.local_source_stream_quarantined("runtime"));
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        1
    );

    runtime
        .apply_local_source_stream_reset("runtime", &preview.fingerprint)
        .expect("apply reset");
    assert!(!runtime.local_source_stream_quarantined("runtime"));
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        0,
        "the abandoned epoch rows must be dropped"
    );

    let queued = runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![runtime_record(b"runtime:after-reset")],
            102,
            &["repo-a".to_owned()],
        )
        .expect("queue after reset");
    let canonical = SignedSegment::from_wire(&queued[0].wire)
        .expect("decode")
        .canonical()
        .clone();
    assert_eq!(canonical.first_cursor().source_epoch(), epoch + 1);
    assert_eq!(canonical.first_cursor().sequence(), 0);
    assert_eq!(canonical.previous_segment_hash(), None);
}

#[test]
fn receiver_accepts_the_reset_epoch_and_records_a_fork_reset_gap() {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut collector = load(temporary.path());

    let first = source_segment(&signing_key, 7, "runtime", 0, None, b"first");
    collector
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &first,
            100,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("accept first epoch");

    let fork = source_segment(&signing_key, 7, "runtime", 0, None, b"conflicting");
    let error = collector
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &fork,
            101,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect_err("a conflicting chain is a fork");
    let quarantine = error.stream_quarantine().expect("structured quarantine");
    assert_eq!(quarantine.stream, "runtime");
    assert_eq!(quarantine.quarantined_epoch, 7);
    assert_eq!(quarantine.next_epoch, 8);
    assert!(
        collector
            .receiver
            .as_ref()
            .expect("receiver")
            .is_quarantined(&Cursor::new("node-a", 7, "runtime", 0).expect("cursor"))
    );

    let reset = source_segment(&signing_key, 8, "runtime", 0, None, b"after-reset");
    collector
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &reset,
            102,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("accept the reset epoch");
    assert!(
        !collector
            .receiver
            .as_ref()
            .expect("receiver")
            .is_quarantined(&Cursor::new("node-a", 8, "runtime", 0).expect("cursor"))
    );
    assert!(collector.snapshot.gaps.iter().any(|gap| {
        gap.stream == "runtime"
            && gap.permanent
            && gap.reason.as_deref() == Some("stream_fork_reset")
    }));
}

#[test]
fn batch_receiver_keeps_the_quarantine_after_rollback_and_restart() {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let temporary = tempfile::tempdir().expect("temporary directory");
    let directory = temporary.path().to_path_buf();
    let mut collector = load(&directory);

    let first = source_segment(&signing_key, 7, "runtime", 0, None, b"first");
    collector
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &first,
            100,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("accept first epoch");

    let fork = source_segment(&signing_key, 7, "runtime", 0, None, b"conflicting");
    let traffic = source_segment(&signing_key, 7, "traffic", 0, None, b"traffic");
    let segments = [&fork, &traffic]
        .into_iter()
        .map(|wire| RepositoryReplicaSegment {
            identity: source_identity.clone(),
            wire: wire.clone(),
        })
        .collect::<Vec<_>>();
    collector
        .receive_wire_batch_from_repository_with_gaps(
            "cluster-a",
            &segments,
            &[],
            101,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect_err("the batch rolls back on the fork");
    drop(collector);

    let restored = load(&directory);
    let quarantined = restored
        .receiver
        .as_ref()
        .expect("receiver")
        .quarantined_streams();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0].stream, "runtime");
    assert_eq!(quarantined[0].next_epoch, 8);
}

#[test]
fn stale_or_unknown_quarantine_reports_do_not_arm_a_stream() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![runtime_record(b"runtime:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue runtime");
    let epoch = runtime.snapshot.local_source.epoch();
    assert!(
        runtime
            .record_local_source_stream_quarantine(&quarantine("runtime-backfill-node-b", epoch))
            .expect("backfill report is ignored")
            == false,
        "a backfill stream keeps its own handoff path"
    );
    assert!(
        runtime
            .record_local_source_stream_quarantine(&quarantine("not-a-stream", epoch))
            .expect("unknown report is ignored")
            == false,
        "an unknown stream name must not grow the control snapshot"
    );
    assert!(runtime.local_source_quarantined_streams().is_empty());

    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");
    let preview = runtime
        .source_stream_reset_preview("runtime")
        .expect("preview");
    runtime
        .apply_local_source_stream_reset("runtime", &preview.fingerprint)
        .expect("apply reset");
    assert!(runtime.local_source_quarantined_streams().is_empty());

    assert!(
        runtime
            .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
            .expect("stale report is ignored")
            == false,
        "a lagging collector replaying the abandoned epoch must not re-arm the stream"
    );
    assert!(runtime.local_source_quarantined_streams().is_empty());
    assert_eq!(
        runtime.local_source_next_sequence("runtime"),
        Some(0),
        "the reset stream keeps capturing at its new epoch"
    );
}

#[test]
fn reset_preview_counts_only_the_rows_below_the_target_epoch() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity.clone(),
            &signing_key,
            vec![
                runtime_record(b"runtime:first"),
                traffic_record(b"traffic:first"),
            ],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue both streams");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");

    let preview = runtime
        .source_stream_reset_preview("runtime")
        .expect("preview");
    assert_eq!(preview.abandoned_epoch, epoch);
    assert_eq!(preview.next_epoch, epoch + 1);
    assert_eq!(
        preview.journal_pending_segments, 1,
        "the preview must count only the abandoned stream, not the whole journal"
    );
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        2
    );

    runtime
        .apply_local_source_stream_reset("runtime", &preview.fingerprint)
        .expect("apply reset");
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        1,
        "only the abandoned stream's rows are deleted"
    );
    assert!(
        !runtime
            .local_source_quarantined_streams()
            .contains("traffic"),
        "an unrelated stream keeps its capture and quarantine state"
    );
}

#[test]
fn a_lagging_collector_accepts_the_reset_epoch_as_a_declared_forward_loss() {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let temporary = tempfile::tempdir().expect("temporary directory");
    let mut lagging = load(temporary.path());

    let first = source_segment(&signing_key, 7, "runtime", 0, None, b"first");
    lagging
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &first,
            100,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("accept epoch 7");

    // The operator reset twice against a different collector: this one never saw epoch 8.
    let jumped = source_segment(&signing_key, 9, "runtime", 0, None, b"after-two-resets");
    lagging
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &jumped,
            101,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("a fresh signed chain is a declared loss, not a retry loop");
    assert!(lagging.snapshot.gaps.iter().any(|gap| {
        gap.stream == "runtime"
            && gap.permanent
            && gap.source_epoch == 7
            && gap.reason.as_deref() == Some("source_retention_expired")
    }));
}

#[test]
fn apply_rejects_a_quarantine_moved_after_the_preview() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![runtime_record(b"runtime:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue runtime");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");
    let preview = runtime
        .source_stream_reset_preview("runtime")
        .expect("preview");

    // A collector replays the same conflict at a later receiver watermark while the operator
    // still holds the earlier fingerprint.
    let mut advanced = quarantine("runtime", epoch);
    advanced.receiver_watermark = 9;
    advanced.next_epoch = epoch.saturating_add(5);
    runtime
        .record_local_source_stream_quarantine(&advanced)
        .expect("record advanced quarantine");

    let error = runtime
        .apply_local_source_stream_reset("runtime", &preview.fingerprint)
        .expect_err("the previewed identity no longer matches");
    assert!(matches!(
        error,
        RepositoryRuntimeError::SourceStreamResetFingerprintMismatch
    ));
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        1,
        "a mismatched reset must not discard the abandoned rows"
    );
}

#[test]
fn resetting_a_stream_that_is_not_quarantined_is_a_typed_conflict() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let runtime = load(temporary.path());

    let error = runtime
        .source_stream_reset_preview("runtime")
        .expect_err("an unquarantined stream has nothing to abandon");
    assert!(matches!(
        error,
        RepositoryRuntimeError::SourceStreamNotQuarantined(ref stream) if stream == "runtime"
    ));
}

#[test]
fn a_quarantined_stream_does_not_hold_the_replay_page_of_the_others() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![
                runtime_record(b"runtime:first"),
                traffic_record(b"traffic:first"),
            ],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue both streams");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");

    let page = runtime.local_source_pending_segments_page();
    assert!(
        page.iter().any(|segment| {
            SignedSegment::from_wire(&segment.wire)
                .expect("decode")
                .canonical()
                .first_cursor()
                .stream()
                == "traffic"
        }),
        "the quarantined stream must not starve the surviving stream"
    );
    assert!(
        page.iter().all(|segment| {
            SignedSegment::from_wire(&segment.wire)
                .expect("decode")
                .canonical()
                .first_cursor()
                .stream()
                != "runtime"
        }),
        "the quarantined stream must stay out of the page"
    );
}
#[test]
fn preview_fingerprint_refuses_a_journal_that_moved_after_the_preview() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![runtime_record(b"runtime:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue runtime");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");
    let preview = runtime
        .source_stream_reset_preview("runtime")
        .expect("preview");
    assert_eq!(preview.journal_pending_segments, 1);

    // The durable row set the operator was shown changes. The fingerprint binds those counts, so
    // the stale preview must be refused before anything is deleted.
    runtime
        .storage
        .discard_source_delivery_journal_stream(
            "runtime",
            epoch,
            preview.next_epoch,
            preview.journal_pending_segments,
            preview.journal_pending_bytes,
            b"{}",
        )
        .expect("remove the previewed row");
    let error = runtime
        .apply_local_source_stream_reset("runtime", &preview.fingerprint)
        .expect_err("the previewed rows no longer exist");
    assert!(
        matches!(
            error,
            RepositoryRuntimeError::SourceStreamResetFingerprintMismatch
        ),
        "a moved journal must not be accepted as the approved delete, got {error:?}"
    );
}

#[test]
fn quarantine_releases_the_in_memory_window_without_losing_the_durable_rows() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![runtime_record(b"runtime:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue runtime");
    let durable_before = runtime
        .storage
        .source_delivery_journal_summary()
        .expect("summary")
        .pending_segments;
    assert_eq!(durable_before, 1);

    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");

    // The terminal stream must stop occupying the bounded replay window...
    assert!(
        runtime.local_source_pending_segments_page().is_empty(),
        "a quarantined stream must not be selected for delivery"
    );
    // ...while its evidence stays in the journal for the operator reset to abandon.
    assert_eq!(
        runtime
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        durable_before,
        "quarantine must keep the unacknowledged rows as evidence"
    );
}

#[test]
fn hydration_ignores_quarantined_rows_when_it_rebuilds_the_window() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![
                runtime_record(b"runtime:first"),
                traffic_record(b"traffic:first"),
            ],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue both streams");
    let epoch = runtime.snapshot.local_source.epoch();
    runtime
        .record_local_source_stream_quarantine(&quarantine("runtime", epoch))
        .expect("record quarantine");

    runtime.clear_local_source_pending_window();
    runtime
        .hydrate_source_delivery_journal()
        .expect("hydrate from the durable journal");

    let page = runtime.local_source_pending_segments_page();
    let streams = page
        .iter()
        .map(|segment| {
            SignedSegment::from_wire(&segment.wire)
                .expect("decode")
                .canonical()
                .first_cursor()
                .stream()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert!(
        streams.iter().any(|stream| stream == "traffic"),
        "the surviving stream must reload, got {streams:?}"
    );
    assert!(
        !streams.iter().any(|stream| stream == "runtime"),
        "the quarantined stream must stay out of the rebuilt window, got {streams:?}"
    );
}

#[test]
fn quarantine_and_acknowledgement_commit_together_or_not_at_all() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    let segments = runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue traffic");
    let epoch = runtime.snapshot.local_source.epoch();

    // The worker applies the quarantine in memory first, then acknowledges the delivered page.
    assert!(runtime.apply_local_source_stream_quarantine_in_memory(&quarantine("traffic", epoch)));
    runtime
        .acknowledge_local_source_segments_via_without_hydrating_with_metrics(
            &segments,
            101,
            "local",
            crate::state::history_storage::SourceDeliveryAttempt {
                now_unix_seconds: 101,
                attempts: 1,
                successes: 1,
                outcome: "response_error",
                target_repository_id: Some("repo-a".to_owned()),
            },
        )
        .expect("acknowledge");

    // Both halves durably land in one commit: the stream becomes terminal and the page leaves the
    // outbox.
    let reloaded = load(temporary.path());
    assert!(
        reloaded.local_source_stream_quarantined("traffic"),
        "the quarantine must survive the restart"
    );
    assert_eq!(
        reloaded
            .storage
            .source_delivery_journal_summary()
            .expect("summary")
            .pending_segments,
        0,
        "the acknowledged page must not be replayed"
    );
}

#[test]
fn an_in_memory_quarantine_is_not_durable_until_a_round_commits_it() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let mut runtime = load(temporary.path());

    runtime
        .queue_local_source_segments_for_repositories(
            "cluster-a",
            source_identity,
            &signing_key,
            vec![traffic_record(b"traffic:first")],
            100,
            &["repo-a".to_owned()],
        )
        .expect("queue traffic");
    let epoch = runtime.snapshot.local_source.epoch();
    assert!(runtime.apply_local_source_stream_quarantine_in_memory(&quarantine("traffic", epoch)));

    // Applying in memory deliberately does not write. Until a round commits it together with an
    // acknowledgement, a crash must not resurrect a terminal state the node never stored.
    let crashed = load(temporary.path());
    assert!(
        !crashed.local_source_stream_quarantined("traffic"),
        "an uncommitted quarantine must not survive a restart"
    );

    // The persistence entry point is what makes it durable on a round with nothing to acknowledge.
    runtime
        .record_local_source_stream_quarantine(&quarantine("traffic", epoch))
        .expect("persist quarantine");
    let restored = load(temporary.path());
    assert!(
        restored.local_source_stream_quarantined("traffic"),
        "the persisted quarantine must survive a restart"
    );
}

#[test]
fn a_failed_batch_never_publishes_a_watermark_ahead_of_committed_records() {
    let signing_key = SigningKey::from_bytes(&[11; 32]);
    let source_identity = identity();
    let temporary = tempfile::tempdir().expect("temporary directory");
    let directory = temporary.path().to_path_buf();
    let mut collector = load(&directory);

    // A good segment lands first, then a forked one rolls the whole batch back.
    let first = source_segment(&signing_key, 7, "traffic", 0, None, b"first");
    collector
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &first,
            100,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("accept the first segment");

    let good = source_segment(&signing_key, 7, "runtime", 0, None, b"runtime-first");
    collector
        .receive_wire_from_repository(
            "cluster-a",
            &source_identity,
            &good,
            101,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect("accept runtime");

    // Now a batch whose second segment forks: the batch must roll back entirely, including the
    // first segment's accepted records, so nothing may claim that progress was made.
    let traffic_next = source_segment(&signing_key, 7, "traffic", 1, None, b"traffic-second");
    let runtime_fork = source_segment(&signing_key, 7, "runtime", 0, None, b"runtime-conflict");
    let segments = [&traffic_next, &runtime_fork]
        .into_iter()
        .map(|wire| RepositoryReplicaSegment {
            identity: source_identity.clone(),
            wire: wire.clone(),
        })
        .collect::<Vec<_>>();
    collector
        .receive_wire_batch_from_repository_with_gaps(
            "cluster-a",
            &segments,
            &[],
            102,
            &["repo-a".to_owned()],
            "repo-a",
        )
        .expect_err("the batch rejects the fork");

    // Traffic must still be exactly where it was before the failed batch: no phantom progress and
    // no lost record from the rolled-back first segment.
    let reloaded = load(&directory);
    let traffic = reloaded
        .receiver
        .as_ref()
        .expect("receiver")
        .continuous_watermark(&Cursor::new("node-a", 7, "traffic", 0).expect("cursor"))
        .expect("watermark")
        .expect("traffic is anchored");
    assert_eq!(
        traffic.sequence(),
        0,
        "the rolled-back batch must not advance traffic"
    );
}
