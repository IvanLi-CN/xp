mod entry;
use super::*;

mod batch;
mod expiry;
#[path = "receive/local_backfill_wire.rs"]
mod local_backfill_wire;
#[path = "receive/local_history_backfill.rs"]
mod local_history_backfill;
mod quarantine;
mod repair;
mod stale_recovery;
mod types;
pub(super) use local_history_backfill::{
    receive_local_history_backfill_page, tombstone_acknowledgements_for_segment,
};
pub(crate) use types::PendingRepositoryMutation;
use types::RepositoryWireRequest;

impl RepositoryReplicaRuntime {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn receive_wire_from_repository_with_gaps(
        &mut self,
        cluster_id: &str,
        identity: &RepositoryNodeIdentity,
        wire: &[u8],
        gaps: &[RepositoryReplicaGap],
        now_unix_seconds: u64,
        ready_repositories: &[String],
        local_repository_id: &str,
    ) -> Result<RepositorySyncReceipt, RepositoryRuntimeError> {
        self.rebuild_if_stale(now_unix_seconds)?;
        let previous_snapshot = self.snapshot.clone();
        let previous_tombstones = self.tombstones.checkpoint();
        if let Err(error) = self.merge_replica_gaps_in_memory(gaps) {
            self.snapshot = previous_snapshot;
            self.tombstones = TombstoneLedger::from_checkpoint(previous_tombstones.clone())?;
            return Err(error);
        }
        let result = self.receive_wire_from_repository_inner(
            RepositoryWireRequest {
                cluster_id,
                identity,
                wire,
                now_unix_seconds,
                ready_repositories,
                local_repository_id,
                allow_retained_anchor: false,
                allow_verified_local_source_replay: false,
                rollback_snapshot: Some(previous_snapshot.clone()),
                discard_gap_evidence_on_error: true,
                allow_retained_sequence_gap: false,
                retained_anchor_checkpoint: None,
            },
            None,
        );
        match result {
            Ok(receipt) => Ok(receipt),
            Err(error) => {
                if !matches!(
                    &error,
                    RepositoryRuntimeError::Protocol(
                        ProtocolError::SequenceGap { .. }
                            | ProtocolError::EpochGap { .. }
                            | ProtocolError::ForkDetected { .. }
                            | ProtocolError::Quarantined { .. }
                    )
                ) {
                    self.snapshot = previous_snapshot;
                    self.tombstones =
                        TombstoneLedger::from_checkpoint(previous_tombstones.clone())?;
                }
                Err(error)
            }
        }
    }

    pub(crate) fn receive_initial_backfill_wire_from_repository(
        &mut self,
        cluster_id: &str,
        identity: &RepositoryNodeIdentity,
        wire: &[u8],
        now_unix_seconds: u64,
        ready_repositories: &[String],
        local_repository_id: &str,
    ) -> Result<RepositorySyncReceipt, RepositoryRuntimeError> {
        self.receive_wire_from_repository_inner_without_rebuild(
            RepositoryWireRequest {
                cluster_id,
                identity,
                wire,
                now_unix_seconds,
                ready_repositories,
                local_repository_id,
                allow_retained_anchor: true,
                allow_verified_local_source_replay: false,
                rollback_snapshot: None,
                discard_gap_evidence_on_error: false,
                allow_retained_sequence_gap: false,
                retained_anchor_checkpoint: None,
            },
            None,
            true,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn receive_initial_backfill_wire_from_repository_with_gaps(
        &mut self,
        cluster_id: &str,
        identity: &RepositoryNodeIdentity,
        wire: &[u8],
        gaps: &[RepositoryReplicaGap],
        now_unix_seconds: u64,
        ready_repositories: &[String],
        local_repository_id: &str,
        allow_retained_sequence_gap: bool,
    ) -> Result<RepositorySyncReceipt, RepositoryRuntimeError> {
        self.receive_initial_backfill_wire_from_repository_with_gaps_and_retained_anchor_state(
            cluster_id,
            identity,
            wire,
            gaps,
            now_unix_seconds,
            ready_repositories,
            local_repository_id,
            allow_retained_sequence_gap,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn receive_initial_backfill_wire_from_repository_with_gaps_and_retained_anchor_state(
        &mut self,
        cluster_id: &str,
        identity: &RepositoryNodeIdentity,
        wire: &[u8],
        gaps: &[RepositoryReplicaGap],
        now_unix_seconds: u64,
        ready_repositories: &[String],
        local_repository_id: &str,
        allow_retained_sequence_gap: bool,
        retained_anchor_checkpoint: Option<RetainedAnchorCheckpointUpdate>,
    ) -> Result<RepositorySyncReceipt, RepositoryRuntimeError> {
        self.rebuild_if_stale(now_unix_seconds)?;
        let previous_snapshot = self.snapshot.clone();
        let previous_tombstones = self.tombstones.checkpoint();
        if let Err(error) = self.merge_replica_gaps_in_memory(gaps) {
            self.snapshot = previous_snapshot;
            self.tombstones = TombstoneLedger::from_checkpoint(previous_tombstones.clone())?;
            return Err(error);
        }
        let result = self.receive_wire_from_repository_inner_without_rebuild(
            RepositoryWireRequest {
                cluster_id,
                identity,
                wire,
                now_unix_seconds,
                ready_repositories,
                local_repository_id,
                allow_retained_anchor: true,
                allow_verified_local_source_replay: false,
                rollback_snapshot: Some(previous_snapshot.clone()),
                discard_gap_evidence_on_error: true,
                allow_retained_sequence_gap,
                retained_anchor_checkpoint,
            },
            None,
            true,
            true,
        );
        match result {
            Ok(receipt) => Ok(receipt),
            Err(error) => {
                if !matches!(
                    &error,
                    RepositoryRuntimeError::Protocol(
                        ProtocolError::SequenceGap { .. }
                            | ProtocolError::EpochGap { .. }
                            | ProtocolError::ForkDetected { .. }
                            | ProtocolError::Quarantined { .. }
                    )
                ) {
                    self.snapshot = previous_snapshot;
                    self.tombstones =
                        TombstoneLedger::from_checkpoint(previous_tombstones.clone())?;
                }
                Err(error)
            }
        }
    }

    fn receive_wire_from_repository_inner_without_rebuild(
        &mut self,
        request: RepositoryWireRequest<'_>,
        mutation_sink: Option<&mut PendingRepositoryMutation>,
        rebuild_if_stale: bool,
        suppress_known_deletions: bool,
    ) -> Result<RepositorySyncReceipt, RepositoryRuntimeError> {
        let RepositoryWireRequest {
            cluster_id,
            identity,
            wire,
            now_unix_seconds,
            ready_repositories,
            local_repository_id,
            allow_retained_anchor,
            allow_verified_local_source_replay,
            rollback_snapshot,
            discard_gap_evidence_on_error,
            allow_retained_sequence_gap,
            retained_anchor_checkpoint,
        } = request;
        if rebuild_if_stale {
            self.rebuild_if_stale(now_unix_seconds)?;
        }
        self.refresh_capacity()?;
        let availability = self.snapshot.capacity.history_write_availability();
        if !availability.allows_history_writes() {
            return Err(RepositoryRuntimeError::WriteStopped(availability));
        }
        let segment = SignedSegment::from_wire(wire)?;
        self.bind_cluster(cluster_id)?;
        self.ensure_receiver()?;
        let persisted_segment_id = hex::encode(Sha256::digest(wire));
        let persisted_segment = self.stored_segment_exists(&persisted_segment_id)?;
        let previous_receiver = self
            .receiver
            .as_ref()
            .expect("receiver initialized")
            .checkpoint()?;
        let previous_snapshot = rollback_snapshot.unwrap_or_else(|| self.snapshot.clone());
        let first_cursor = segment.canonical().first_cursor();
        let last_cursor = segment.canonical().last_cursor();
        self.apply_retained_anchor_checkpoint(retained_anchor_checkpoint.clone())?;
        if self.snapshot.gaps.iter().any(|gap| {
            gap.permanent
                && gap.source_node_id == first_cursor.source_node_id()
                && gap.source_epoch == first_cursor.source_epoch()
                && gap.stream == first_cursor.stream()
                && first_cursor.sequence() <= gap.last_sequence
                && last_cursor.sequence() >= gap.first_sequence
        }) {
            return Err(RepositoryRuntimeError::Protocol(
                ProtocolError::PermanentGap,
            ));
        }
        self.tombstones
            .reconcile_ready_repositories(ready_repositories)?;
        let mut mutation = PendingRepositoryMutation {
            target_repository_id: local_repository_id.to_owned(),
            progress_at_unix_seconds: Some(now_unix_seconds),
            ..PendingRepositoryMutation::default()
        };
        let expired_tombstones = match self.expire_tombstones(now_unix_seconds, &mut mutation) {
            Ok(expired) => expired,
            Err(error) => {
                self.restore(&previous_receiver, previous_snapshot.clone())?;
                return Err(error);
            }
        };
        if let Some(gap) = self.snapshot.gaps.iter().find(|gap| {
            gap.permanent
                && gap.source_node_id == first_cursor.source_node_id()
                && gap.source_epoch == first_cursor.source_epoch()
                && gap.stream == first_cursor.stream()
                && gap.last_sequence.checked_add(1) == Some(first_cursor.sequence())
        }) {
            let result = self
                .receiver
                .as_mut()
                .expect("receiver initialized")
                .advance_declared_sequence_gap(first_cursor, gap.first_sequence, gap.last_sequence);
            if let Err(error) = result {
                self.restore(&previous_receiver, previous_snapshot.clone())?;
                return Err(error.into());
            }
        }
        let retained_anchor_gap = if allow_retained_sequence_gap {
            let watermark = self
                .receiver
                .as_ref()
                .expect("receiver initialized")
                .continuous_watermark(first_cursor);
            let watermark = match watermark {
                Ok(watermark) => watermark,
                Err(error) => {
                    self.restore(&previous_receiver, previous_snapshot.clone())?;
                    return Err(error.into());
                }
            };
            watermark.and_then(|watermark| {
                let expected = watermark.sequence().checked_add(1)?;
                (first_cursor.sequence() > expected).then_some((expected, first_cursor.sequence()))
            })
        } else {
            None
        };
        let persisted_acceptance = if persisted_segment {
            let result = self
                .receiver
                .as_ref()
                .expect("receiver initialized")
                .accept_persisted_duplicate(&segment, identity);
            match result {
                Ok(acceptance) => acceptance,
                Err(error) => {
                    self.restore(&previous_receiver, previous_snapshot.clone())?;
                    return Err(error.into());
                }
            }
        } else {
            None
        };
        let local_source_replay_acceptance = if allow_verified_local_source_replay {
            self.receiver
                .as_ref()
                .expect("receiver initialized")
                .accept_verified_local_source_replay(&segment, identity)
                .map_err(RepositoryRuntimeError::from)?
        } else {
            None
        };
        // A quarantined stream that returns on a fresh chain is an operator-approved reset, not a
        // retention expiry. Record the loss with the correct reason before acceptance clears it.
        let quarantined_rotation = self
            .receiver
            .as_ref()
            .expect("receiver initialized")
            .is_quarantined(first_cursor);
        let acceptance = if let Some(acceptance) = persisted_acceptance {
            Ok(acceptance)
        } else if let Some(acceptance) = local_source_replay_acceptance {
            Ok(acceptance)
        } else if suppress_known_deletions && (allow_retained_anchor || allow_retained_sequence_gap)
        {
            let tombstones = &self.tombstones;
            self.receiver
                .as_mut()
                .expect("receiver initialized")
                .accept_retained_historical(
                    &segment,
                    identity,
                    allow_retained_sequence_gap,
                    |cursor, record| {
                        repair::is_known_deleted(tombstones, segment.canonical(), cursor, record)
                    },
                )
        } else if allow_retained_sequence_gap {
            self.receiver
                .as_mut()
                .expect("receiver initialized")
                .accept_retained_anchor_with_sequence_gap(&segment, identity)
        } else if allow_retained_anchor {
            self.receiver
                .as_mut()
                .expect("receiver initialized")
                .accept_retained_anchor(&segment, identity)
        } else if suppress_known_deletions {
            let tombstones = &self.tombstones;
            self.receiver
                .as_mut()
                .expect("receiver initialized")
                .accept_historical(&segment, identity, |cursor, record| {
                    repair::is_known_deleted(tombstones, segment.canonical(), cursor, record)
                })
        } else {
            self.receiver
                .as_mut()
                .expect("receiver initialized")
                .accept(&segment, identity)
        };
        let acceptance = match acceptance {
            Ok(acceptance) => acceptance,
            Err(error) => {
                let quarantine = error.stream_quarantine().cloned();
                let records_gap = matches!(
                    error,
                    ProtocolError::SequenceGap { .. }
                        | ProtocolError::EpochGap { .. }
                        | ProtocolError::ForkDetected { .. }
                );
                if discard_gap_evidence_on_error {
                    self.restore(&previous_receiver, previous_snapshot.clone())?;
                    if let ProtocolError::SequenceGap { expected, actual } = error {
                        self.record_sequence_gap(segment.canonical(), expected, actual);
                    } else if records_gap && quarantine.is_none() {
                        // A fork is reported as one terminal quarantine: repeating it must not
                        // append a fresh permanent gap on every delivery cycle.
                        self.record_gap(segment.canonical(), true);
                    }
                    // Inside a batch the caller owns control-state persistence: this path restored
                    // the receiver to the segment before, but the snapshot is the batch start, so
                    // writing here would publish a watermark covering records that still live only
                    // in the uncommitted mutation.
                    if mutation_sink.is_none() {
                        if let Some(quarantine) = &quarantine {
                            self.persist_stream_quarantine(quarantine)?;
                        } else if records_gap {
                            self.persist_control_state()?;
                        }
                    }
                } else {
                    if let ProtocolError::SequenceGap { expected, actual } = error {
                        self.record_sequence_gap(segment.canonical(), expected, actual);
                    } else if records_gap && quarantine.is_none() {
                        self.record_gap(segment.canonical(), true);
                    }
                    if mutation_sink.is_none() {
                        if let Some(quarantine) = &quarantine {
                            self.persist_stream_quarantine(quarantine)?;
                        } else if records_gap || expired_tombstones {
                            self.persist_or_restore_with_mutation(
                                &previous_receiver,
                                &previous_snapshot,
                                mutation,
                            )?;
                        }
                    }
                }
                return Err(error.into());
            }
        };
        if matches!(acceptance, Acceptance::Duplicate { .. }) {
            // A peer can report an already repaired gap during anti-entropy. The segment is
            // still authoritative evidence that its covered cursor range is present locally.
            self.clear_repaired_gaps(segment.canonical());
            if mutation_sink.is_none() {
                self.persist_or_restore_with_mutation(
                    &previous_receiver,
                    &previous_snapshot,
                    mutation,
                )?;
            } else if let Some(sink) = mutation_sink {
                sink.expired_tombstones
                    .append(&mut mutation.expired_tombstones);
                self.snapshot.receiver = Some(
                    self.receiver
                        .as_ref()
                        .expect("receiver initialized")
                        .checkpoint()?,
                );
                self.snapshot.tombstones = self.tombstones.checkpoint();
            }
            let acknowledgements = ready_repositories
                .iter()
                .any(|repository_id| repository_id == local_repository_id)
                .then(|| {
                    tombstone_acknowledgements_for_segment(segment.canonical(), local_repository_id)
                })
                .transpose()?;
            return Ok(sync_receipt(
                acceptance,
                availability,
                acknowledgements.unwrap_or_default(),
            ));
        }

        if let Some((expected, actual)) = retained_anchor_gap {
            self.record_retained_anchor_gap(segment.canonical(), expected, actual);
        }

        if let Some(gap) = acceptance.gap() {
            self.record_epoch_rotation_gap(
                gap,
                segment.canonical().opened_at_unix_seconds(),
                if quarantined_rotation {
                    "stream_fork_reset"
                } else {
                    "source_retention_expired"
                },
            );
        }
        let tombstone_acknowledgements = match self.append_known_records(
            segment.canonical(),
            now_unix_seconds,
            ready_repositories,
            local_repository_id,
            &mut mutation,
            suppress_known_deletions,
        ) {
            Ok(acknowledgements) => acknowledgements,
            Err(error) => {
                self.restore(&previous_receiver, previous_snapshot)?;
                return Err(error);
            }
        };
        if let Err(error) = self.store_segment(identity, wire, &mut mutation) {
            self.restore(&previous_receiver, previous_snapshot)?;
            return Err(error);
        }
        self.clear_repaired_gaps(segment.canonical());
        if let Err(error) = self.record_source_received(segment.canonical(), now_unix_seconds) {
            self.restore(&previous_receiver, previous_snapshot)?;
            return Err(error);
        }
        // A forward keyset cursor must survive continuous ingestion. New rows at or before the
        // completed cursor are handled by a bounded restart below; newer rows are reached by the
        // current pass without starving the rest of the retained window.
        self.reopen_retention_compaction_for_late_record(segment.canonical());
        self.snapshot.last_verified_unix_seconds = Some(now_unix_seconds);
        if let Some(sink) = mutation_sink {
            sink.records.append(&mut mutation.records);
            sink.tombstones.append(&mut mutation.tombstones);
            sink.expired_tombstones
                .append(&mut mutation.expired_tombstones);
            sink.segments.append(&mut mutation.segments);
            sink.applied_canonical_segments
                .append(&mut mutation.applied_canonical_segments);
            self.snapshot.receiver = Some(
                self.receiver
                    .as_ref()
                    .expect("receiver initialized")
                    .checkpoint()?,
            );
            self.snapshot.tombstones = self.tombstones.checkpoint();
        } else {
            self.persist_or_restore_with_mutation(
                &previous_receiver,
                &previous_snapshot,
                mutation,
            )?;
            // Retention is a separate, retryable maintenance pass. It must never make a
            // just-accepted segment half durable with its control checkpoint.
            if let Err(error) = self.prune_retention(now_unix_seconds) {
                self.storage_degraded = true;
                tracing::warn!(
                    error = %error,
                    "history retention maintenance deferred after receive"
                );
            }
        }
        Ok(sync_receipt(
            acceptance,
            availability,
            tombstone_acknowledgements,
        ))
    }

    fn apply_retained_anchor_checkpoint(
        &mut self,
        update: Option<RetainedAnchorCheckpointUpdate>,
    ) -> Result<(), RepositoryRuntimeError> {
        let Some(update) = update else {
            return Ok(());
        };
        let checkpoint = self
            .snapshot
            .initial_peer_backfills
            .entry(update.peer_node_id)
            .or_default();
        if let Some(existing_response_id) = checkpoint.retained_anchor_repair_response_id.as_ref()
            && existing_response_id != &update.response_id
        {
            return Err(RepositoryRuntimeError::Storage(
                "retained anchor repair response changed before completion".to_owned(),
            ));
        }
        if update.response_complete {
            checkpoint.retained_anchor_repair_response_id = None;
        } else {
            checkpoint.retained_anchor_repair_response_id = Some(update.response_id);
        }
        if update.allowance_complete {
            checkpoint.retained_anchor_repair_response_seen = true;
            checkpoint.retained_anchor_repair_response_id = None;
        }
        checkpoint.retained_anchor_streams = update.streams;
        Ok(())
    }

    pub(super) fn bind_cluster(&mut self, cluster_id: &str) -> Result<(), RepositoryRuntimeError> {
        match self.snapshot.cluster_id.as_deref() {
            Some(existing) if existing != cluster_id => {
                Err(RepositoryRuntimeError::ClusterBindingMismatch)
            }
            Some(_) => Ok(()),
            None => {
                self.snapshot.cluster_id = Some(cluster_id.to_owned());
                Ok(())
            }
        }
    }

    pub(super) fn ensure_receiver(&mut self) -> Result<(), RepositoryRuntimeError> {
        if self.receiver.is_none() {
            let cluster_id = self
                .snapshot
                .cluster_id
                .clone()
                .ok_or(RepositoryRuntimeError::ClusterBindingMismatch)?;
            self.receiver = Some(SegmentReceiver::for_cluster(cluster_id, known_schemas()));
        }
        Ok(())
    }

    pub(super) fn append_known_records(
        &mut self,
        segment: &crate::history_sync::CanonicalSegment,
        now_unix_seconds: u64,
        ready_repositories: &[String],
        local_repository_id: &str,
        mutation: &mut PendingRepositoryMutation,
        suppress_known_deletions: bool,
    ) -> Result<Vec<RepositoryTombstoneAcknowledgement>, RepositoryRuntimeError> {
        let mut acknowledgements = Vec::new();
        let passes = if suppress_known_deletions { 2 } else { 1 };
        for pass in 0..passes {
            for (offset, record) in segment.records().iter().enumerate() {
                if suppress_known_deletions && record.is_tombstone() != (pass == 0) {
                    continue;
                }
                if !is_known_schema(record) {
                    continue;
                }
                let sequence = segment
                    .first_cursor()
                    .sequence()
                    .checked_add(
                        u64::try_from(offset)
                            .map_err(|_| RepositoryRuntimeError::StateLimitExceeded)?,
                    )
                    .ok_or(RepositoryRuntimeError::StateLimitExceeded)?;
                let (schema_id, schema_version) = record.schema();
                let cursor = ReplicaCursor::new(
                    segment.first_cursor().source_node_id(),
                    segment.first_cursor().source_epoch(),
                    segment.first_cursor().stream(),
                    sequence,
                )?;
                let replica_record = ReplicaRecord::new(
                    &cursor,
                    record.subject_node_id(),
                    record.observer_node_id(),
                    schema_id,
                    schema_version,
                    record.record_key().to_vec(),
                    record.payload_bytes().to_vec(),
                )?;
                let key = replica_record.key();
                if record.is_tombstone() {
                    let target_stream = source_stream_for_schema(schema_id).ok_or_else(|| {
                        RepositoryRuntimeError::Storage(format!(
                            "tombstone schema has no target stream: {schema_id}"
                        ))
                    })?;
                    let target_stream = super::error::backfill_target_stream(
                        segment.first_cursor().stream(),
                        target_stream,
                    )?;
                    let target_cursor = ReplicaCursor::new(
                        segment.first_cursor().source_node_id(),
                        segment.first_cursor().source_epoch(),
                        &target_stream,
                        sequence,
                    )?;
                    let target_key = ReplicaRecord::new(
                        &target_cursor,
                        record.subject_node_id(),
                        record.observer_node_id(),
                        schema_id,
                        schema_version,
                        record.record_key().to_vec(),
                        record.payload_bytes().to_vec(),
                    )?
                    .key();
                    self.delete_records_for_tombstone(&target_key, mutation)?;
                    self.protect_tombstone_origin(&key, mutation)?;
                    self.tombstones
                        .tombstone(key, now_unix_seconds, ready_repositories)?;
                    if ready_repositories
                        .iter()
                        .any(|repository_id| repository_id == local_repository_id)
                    {
                        self.tombstones
                            .acknowledge(replica_record.key(), local_repository_id)?;
                        acknowledgements.push(RepositoryTombstoneAcknowledgement {
                            key: replica_record.key(),
                            repository_id: local_repository_id.to_owned(),
                        });
                    }
                    // Query paths exclude this row. Its cursor lets a joining repository
                    // reconstruct deletion protection after the signed repair cache expires.
                    let stored = StoredRecord::from_record(
                        segment.closed_at_unix_seconds(),
                        now_unix_seconds,
                        &cursor,
                        record,
                    );
                    if self.uses_sqlite_history() {
                        self.reset_partition_summary_cache();
                        mutation.records.push(stored.sqlite_row()?);
                    } else {
                        self.snapshot.records.push(stored);
                    }
                    continue;
                } else if !self.tombstones.allows(&key) {
                    if suppress_known_deletions {
                        // The signed segment is still stored and advances its verified stream.
                        // Only the record dominated by a durable tombstone is omitted.
                        continue;
                    }
                    return Err(RepositoryRuntimeError::Protocol(
                        ProtocolError::ResurrectionPrevented,
                    ));
                }
                let stored = StoredRecord::from_record(
                    segment.closed_at_unix_seconds(),
                    now_unix_seconds,
                    &cursor,
                    record,
                );
                if self.uses_sqlite_history() {
                    self.update_partition_summary_for_record(&stored)?;
                    mutation.records.push(stored.sqlite_row()?);
                } else {
                    self.snapshot.records.push(stored);
                }
            }
        }
        Ok(acknowledgements)
    }

    pub(super) fn clear_repaired_gaps(&mut self, segment: &crate::history_sync::CanonicalSegment) {
        let first = segment.first_cursor().sequence();
        let last = segment.last_cursor().sequence();
        let mut remaining = Vec::with_capacity(self.snapshot.gaps.len().saturating_add(1));
        for gap in self.snapshot.gaps.drain(..) {
            if gap.source_node_id != segment.first_cursor().source_node_id()
                || gap.source_epoch != segment.first_cursor().source_epoch()
                || gap.stream != segment.first_cursor().stream()
                || last < gap.first_sequence
                || first > gap.last_sequence
            {
                remaining.push(gap);
                continue;
            }
            if gap.first_sequence < first {
                let mut before = gap.clone();
                before.last_sequence = first - 1;
                remaining.push(before);
            }
            if last < gap.last_sequence {
                let mut after = gap;
                after.first_sequence = last + 1;
                remaining.push(after);
            }
        }
        self.snapshot.gaps = remaining;
    }

    pub(super) fn reopen_retention_compaction_for_late_record(
        &mut self,
        segment: &crate::history_sync::CanonicalSegment,
    ) {
        let Some(cursor) = self.snapshot.retention_compaction_cursor.as_ref() else {
            return;
        };
        let first = segment.first_cursor();
        let incoming = (
            segment.opened_at_unix_seconds(),
            first.source_node_id(),
            first.source_epoch(),
            first.stream(),
            first.sequence(),
        );
        let completed = (
            cursor.observed_start_unix_seconds,
            cursor.source_node_id.as_str(),
            cursor.source_epoch,
            cursor.stream.as_str(),
            cursor.sequence,
        );
        if incoming <= completed {
            self.snapshot.retention_compaction_cursor = None;
            self.snapshot.retention_compaction_continuation = None;
        }
    }

    pub(super) fn delete_records_for_tombstone(
        &mut self,
        key: &ReplicaRecordKey,
        mutation: &mut PendingRepositoryMutation,
    ) -> Result<(), RepositoryRuntimeError> {
        let (schema_id, schema_version) = key.schema();
        let prefix = key.record_key().ends_with(b":");
        for evidence in &mut self.snapshot.prefix_recoveries {
            evidence.delete_records(key, prefix)?;
        }
        if self.uses_sqlite_history() {
            self.reset_partition_summary_cache();
            mutation.tombstones.push(RepositoryHistoryTombstone {
                source_node_id: key.source_node_id().to_owned(),
                source_epoch: key.source_epoch(),
                stream: key.stream().to_owned(),
                source_stream: None,
                subject_node_id: key.subject_node_id().to_owned(),
                observer_node_id: key.observer_node_id().to_owned(),
                schema_id: schema_id.to_owned(),
                schema_version,
                record_key: key.record_key().to_vec(),
                prefix,
            });
        } else {
            self.snapshot
                .records
                .retain(|record| record.tombstone || !record.matches_tombstone_key(key, prefix));
        }
        Ok(())
    }

    pub(super) fn persist_or_restore(
        &mut self,
        previous_receiver: &SegmentReceiverCheckpoint,
        previous_snapshot: &RepositoryReplicaSnapshot,
    ) -> Result<(), RepositoryRuntimeError> {
        self.persist_or_restore_with_mutation(
            previous_receiver,
            previous_snapshot,
            PendingRepositoryMutation::default(),
        )
    }

    pub(super) fn persist_or_restore_with_mutation(
        &mut self,
        previous_receiver: &SegmentReceiverCheckpoint,
        previous_snapshot: &RepositoryReplicaSnapshot,
        mutation: PendingRepositoryMutation,
    ) -> Result<(), RepositoryRuntimeError> {
        self.snapshot.receiver = Some(
            self.receiver
                .as_ref()
                .expect("receiver initialized")
                .checkpoint()?,
        );
        self.snapshot.tombstones = self.tombstones.checkpoint();
        let bytes = serde_json::to_vec(&self.snapshot_for_persistence())
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if bytes.len() > MAX_RUNTIME_STATE_BYTES {
            self.restore(previous_receiver, previous_snapshot.clone())?;
            return Err(RepositoryRuntimeError::StateLimitExceeded);
        }
        let result = if self.uses_sqlite_history() {
            self.storage
                .commit_repository_replica_mutation(mutation.into_storage_mutation(), &bytes)
                .map(|outcome| outcome.maintenance_degraded)
        } else {
            self.storage
                .write(REPOSITORY_REPLICA_KEY, &bytes)
                .map(|()| false)
        };
        match result {
            Ok(maintenance_degraded) => self.storage_degraded |= maintenance_degraded,
            Err(error) => {
                self.restore(previous_receiver, previous_snapshot.clone())?;
                if self.uses_sqlite_history() {
                    self.storage_degraded = true;
                }
                return Err(RepositoryRuntimeError::Storage(error.to_string()));
            }
        }
        Ok(())
    }

    pub(super) fn persist_import_mutation(
        &mut self,
        previous_snapshot: RepositoryReplicaSnapshot,
        mutation: PendingRepositoryMutation,
    ) -> Result<(), RepositoryRuntimeError> {
        self.snapshot.tombstones = self.tombstones.checkpoint();
        let bytes = serde_json::to_vec(&self.snapshot_for_persistence())
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if bytes.len() > MAX_RUNTIME_STATE_BYTES {
            self.snapshot = previous_snapshot;
            self.tombstones = TombstoneLedger::from_checkpoint(self.snapshot.tombstones.clone())?;
            return Err(RepositoryRuntimeError::StateLimitExceeded);
        }
        let result = if self.uses_sqlite_history() {
            self.storage
                .commit_repository_replica_mutation(mutation.into_storage_mutation(), &bytes)
                .map(|outcome| outcome.maintenance_degraded)
        } else {
            self.storage
                .write(REPOSITORY_REPLICA_KEY, &bytes)
                .map(|()| false)
        };
        match result {
            Ok(maintenance_degraded) => self.storage_degraded |= maintenance_degraded,
            Err(error) => {
                self.snapshot = previous_snapshot;
                self.tombstones =
                    TombstoneLedger::from_checkpoint(self.snapshot.tombstones.clone())?;
                if self.uses_sqlite_history() {
                    self.storage_degraded = true;
                }
                return Err(RepositoryRuntimeError::Storage(error.to_string()));
            }
        }
        Ok(())
    }

    pub(super) fn restore(
        &mut self,
        previous_receiver: &SegmentReceiverCheckpoint,
        previous_snapshot: RepositoryReplicaSnapshot,
    ) -> Result<(), RepositoryRuntimeError> {
        let cluster_id = self
            .snapshot
            .cluster_id
            .clone()
            .ok_or(RepositoryRuntimeError::ClusterBindingMismatch)?;
        self.receiver = Some(SegmentReceiver::from_checkpoint(
            cluster_id,
            known_schemas(),
            previous_receiver.clone(),
        )?);
        self.snapshot = previous_snapshot;
        self.tombstones = TombstoneLedger::from_checkpoint(self.snapshot.tombstones.clone())?;
        Ok(())
    }

    pub(super) fn record_source_received_from_cursor(
        &mut self,
        cursor: &ReplicaCursor,
        now_unix_seconds: u64,
    ) {
        let source_node_id = cursor.source_node_id().to_owned();
        if !self
            .snapshot
            .source_last_received_unix_seconds
            .contains_key(&source_node_id)
            && self.snapshot.source_last_received_unix_seconds.len() == 4_096
        {
            self.snapshot.history_truncated = true;
            return;
        }
        self.snapshot
            .source_last_received_unix_seconds
            .insert(source_node_id, now_unix_seconds);
    }

    pub(super) fn rebuild_if_stale(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<(), RepositoryRuntimeError> {
        let Some(last_verified) = self.snapshot.last_verified_unix_seconds else {
            return Ok(());
        };
        if !ReplicaFreshness::new(last_verified, TOMBSTONE_HORIZON_SECONDS)
            .requires_rebuild(now_unix_seconds)
        {
            return Ok(());
        }
        self.ensure_no_local_backfill_inflight_for_rebuild()?;
        let cluster_id = self.snapshot.cluster_id.clone();
        let mut local_source = self.snapshot.local_source.clone();
        local_source.rotate_after_repository_rebuild()?;
        if let (Some(cluster_id), Some(node_id)) = (cluster_id.as_deref(), local_source.node_id()) {
            let result = self.storage.record_repository_source_epoch(
                cluster_id,
                node_id,
                local_source.epoch(),
            );
            self.finish_storage_write(result)?;
        }
        if self.storage.is_sqlite() {
            let result = self.storage.clear_repository_history();
            self.finish_storage_write(result)?;
        }
        self.snapshot = RepositoryReplicaSnapshot {
            cluster_id: cluster_id.clone(),
            external_history: self.storage.is_sqlite(),
            legacy_segment_cursor_index_complete: self.storage.is_sqlite(),
            local_source,
            ..RepositoryReplicaSnapshot::default()
        };
        self.tombstones = TombstoneLedger::new(TOMBSTONE_HORIZON_SECONDS);
        self.receiver =
            cluster_id.map(|cluster_id| SegmentReceiver::for_cluster(cluster_id, known_schemas()));
        self.persist_control_state()
    }
}

pub(crate) fn source_stream_for_schema(schema_id: &str) -> Option<&'static str> {
    Some(match schema_id {
        "runtime.v1" => "runtime",
        "path_health.v1" => "path_health",
        "traffic.v1" => "traffic",
        "connections.v1" => "connections",
        "ip_usage.v1" => "ip_usage",
        crate::uptime_monitor::UPTIME_HISTORY_SCHEMA => {
            crate::uptime_monitor::UPTIME_HISTORY_STREAM
        }
        crate::resource_monitoring::RESOURCE_HISTORY_SCHEMA => {
            crate::resource_monitoring::RESOURCE_HISTORY_STREAM
        }
        crate::tcp_connection_history::TCP_CONNECTION_HISTORY_SCHEMA => {
            crate::tcp_connection_history::TCP_CONNECTION_HISTORY_STREAM
        }
        _ => return None,
    })
}
