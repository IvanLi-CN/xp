use super::super::{
    MAX_RUNTIME_STATE_BYTES, REPOSITORY_REPLICA_KEY, RepositoryReplicaRuntime,
    RepositoryRuntimeError, SourceStreamResetPreview,
};
use super::backpressure_gap_stream;
use crate::history_sync::StreamQuarantine;
use crate::state::history_repository::replica::is_resettable_source_stream;
use sha2::{Digest as _, Sha256};

impl RepositoryReplicaRuntime {
    /// Persist a collector-reported terminal stream conflict. The stream keeps its unacknowledged
    /// rows as evidence, stops capturing new records, and waits for an explicit reset.
    pub(crate) fn record_local_source_stream_quarantine(
        &mut self,
        quarantine: &StreamQuarantine,
    ) -> Result<bool, RepositoryRuntimeError> {
        let previous = self.snapshot.local_source.clone();
        let newly_applied = self.apply_local_source_stream_quarantine_in_memory(quarantine);
        let already_held = self
            .snapshot
            .local_source
            .quarantined_streams
            .get(&quarantine.stream)
            .is_some_and(|existing| *existing == *quarantine);
        // An identical entry may exist only in memory: the delivery loop applies it in memory and
        // then relies on this call to make it durable when the round had nothing to acknowledge.
        // Skip the write only when the state is genuinely unchanged and already durable, which the
        // caller cannot distinguish -- so persist whenever an entry is held.
        if !newly_applied && !already_held {
            return Ok(false);
        }
        // A terminal stream leaves the delivery page, so a long quarantine does not reach here on
        // every cycle: only a round whose collector answered with a conflict does.
        if let Err(error) = self.persist_control_state() {
            self.snapshot.local_source = previous;
            return Err(error);
        }
        Ok(newly_applied)
    }

    /// Apply a terminal stream conflict to the in-memory control state without persisting it.
    ///
    /// The delivery loop uses this so a quarantine can ride the acknowledgement transaction that
    /// already writes the control snapshot: the stream becomes terminal and the delivered segments
    /// leave the journal together, instead of a failed quarantine write costing a whole round of
    /// already-accepted delivery.
    pub(crate) fn apply_local_source_stream_quarantine_in_memory(
        &mut self,
        quarantine: &StreamQuarantine,
    ) -> bool {
        if quarantine.source_node_id != self.snapshot.local_source.node_id().unwrap_or_default() {
            return false;
        }
        // Only a known durable stream may become terminal. A Ready member answers with the identity
        // from its own receiver state, but a malformed or hostile reply must not grow the bounded
        // control snapshot with arbitrary keys.
        if !is_resettable_source_stream(&quarantine.stream) {
            return false;
        }
        if self
            .snapshot
            .local_source
            .quarantined_streams
            .get(&quarantine.stream)
            .is_some_and(|existing| *existing == *quarantine)
        {
            return false;
        }
        // A lagging collector can replay the conflict an earlier reset already abandoned. Compare
        // against the stream's own epoch: the quarantine entry itself is gone after a reset, so
        // re-arming the old epoch would halt capture for data that no longer exists.
        if quarantine.quarantined_epoch
            < self.snapshot.local_source.stream_epoch(&quarantine.stream)
        {
            return false;
        }
        self.snapshot
            .local_source
            .quarantined_streams
            .insert(quarantine.stream.clone(), quarantine.clone());
        // With SQLite the wires are already durable, so dropping the in-memory copy keeps a
        // terminal stream from occupying the bounded replay window the other streams need. Without
        // SQLite that window *is* the journal: the only copy an operator reset can abandon.
        if self.storage.is_sqlite()
            && let Some(state) = self
                .snapshot
                .local_source
                .streams
                .get_mut(&quarantine.stream)
        {
            state.pending.clear();
        }
        true
    }

    /// Repair durable state left by an epoch adoption from before the journal discard existed:
    /// the abandoned rows stayed queued ahead of the fresh chain, and a stream zeroed to sequence
    /// 0 still carried the abandoned predecessor hash, so the receiver could not accept the new
    /// chain as fresh. Only streams in that exact shape are repaired.
    pub(crate) fn repair_adopted_source_epoch_state(
        &mut self,
    ) -> Result<usize, RepositoryRuntimeError> {
        if self.snapshot.local_source.epoch == 0 {
            return Ok(0);
        }
        let node_epoch = self.snapshot.local_source.epoch;
        let matched = self
            .snapshot
            .local_source
            .streams
            .iter()
            .filter(|(stream, state)| {
                !self
                    .snapshot
                    .local_source
                    .quarantined_streams
                    .contains_key(*stream)
                    && state.next_sequence == 0
                    && state.previous_segment_hash.is_some()
            })
            .map(|(stream, state)| (stream.clone(), state.epoch))
            .collect::<Vec<_>>();
        if matched.is_empty() {
            return Ok(0);
        }
        let mut repaired = Vec::with_capacity(matched.len());
        for (stream, previous_epoch) in &matched {
            // A stream that had its own epoch at or above the node epoch must move past that
            // abandoned generation; every other repaired stream follows the node epoch it was
            // adopted to.
            let minimum_epoch = if *previous_epoch != 0 && *previous_epoch >= node_epoch {
                previous_epoch
                    .checked_add(1)
                    .filter(|epoch| *epoch <= i64::MAX as u64)
                    .ok_or(RepositoryRuntimeError::StateLimitExceeded)?
            } else {
                node_epoch
            };
            repaired.push((stream.clone(), minimum_epoch));
        }
        let previous_snapshot = self.snapshot.clone();
        let mut repaired_tombstone = false;
        for ((stream, previous_epoch), (_, minimum_epoch)) in matched.iter().zip(&repaired) {
            if let Some(state) = self.snapshot.local_source.streams.get_mut(stream) {
                state.epoch = if *previous_epoch != 0 && *previous_epoch >= node_epoch {
                    *minimum_epoch
                } else {
                    0
                };
                state.previous_segment_hash = None;
            }
            if stream == "tombstone" {
                repaired_tombstone = true;
            }
        }
        if repaired_tombstone {
            // Tombstones are scoped to their source epoch, so markers left by the abandoned chain
            // must be cleared to re-emit every durable deletion intent in the new epoch.
            self.snapshot.local_source.deletion_marker_keys.clear();
        }
        // The adopted epoch restarts the replay window, exactly like a live adoption.
        self.snapshot.local_source.replay_window_cursor = None;
        let bytes = serde_json::to_vec(&self.snapshot_for_persistence())
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if bytes.len() > MAX_RUNTIME_STATE_BYTES {
            self.snapshot = previous_snapshot;
            return Err(RepositoryRuntimeError::StateLimitExceeded);
        }
        let result = if self.storage.is_sqlite() {
            self.storage
                .discard_source_delivery_journal_before_epochs(&repaired, Some(&bytes))
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
        } else {
            self.storage
                .write(REPOSITORY_REPLICA_KEY, &bytes)
                .map(|_| 0)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
        };
        match result {
            Ok(discarded) => Ok(discarded),
            Err(error) => {
                self.snapshot = previous_snapshot;
                Err(error)
            }
        }
    }

    pub(crate) fn source_stream_reset_preview(
        &self,
        stream: &str,
    ) -> Result<SourceStreamResetPreview, RepositoryRuntimeError> {
        let Some(quarantine) = self.snapshot.local_source.quarantined_stream(stream) else {
            return Err(RepositoryRuntimeError::SourceStreamNotQuarantined(
                stream.to_owned(),
            ));
        };
        let abandoned_epoch = self
            .snapshot
            .local_source
            .stream_epoch(stream)
            .max(quarantine.quarantined_epoch);
        // The receiver accepts a reset only as the exact epoch it asked for. Never jump past it:
        // another collector that is one epoch behind would answer `EpochGap` forever, and that
        // error is not a quarantine, so no reset entry point would accept it.
        let next_epoch = abandoned_epoch
            .checked_add(1)
            .filter(|epoch| *epoch <= i64::MAX as u64)
            .ok_or(RepositoryRuntimeError::StateLimitExceeded)?
            .max(quarantine.next_epoch);
        let (journal_pending_segments, journal_pending_bytes) = if self.storage.is_sqlite() {
            self.storage
                .source_delivery_journal_stream_usage(stream, next_epoch)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        } else {
            // Without SQLite the deferred in-memory window is the journal, and those wires are the
            // only copy. Report exactly what apply is about to drop, so the operator approves the
            // same loss the SQLite path would describe.
            let pending = self
                .snapshot
                .local_source
                .streams
                .get(stream)
                .map(|state| {
                    let (front, back) = state.pending.as_slices();
                    front.iter().chain(back).collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (
                pending.len(),
                pending
                    .iter()
                    .map(|segment| u64::try_from(segment.wire.len()).unwrap_or(u64::MAX))
                    .fold(0_u64, u64::saturating_add),
            )
        };
        let mut preview = SourceStreamResetPreview {
            stream: stream.to_owned(),
            abandoned_epoch,
            receiver_watermark: quarantine.receiver_watermark,
            next_epoch,
            journal_pending_segments,
            journal_pending_bytes,
            fingerprint: String::new(),
        };
        preview.fingerprint = stream_reset_fingerprint(
            self.snapshot.cluster_id.as_deref().unwrap_or_default(),
            self.snapshot.local_source.node_id().unwrap_or_default(),
            stream,
            quarantine,
            &preview,
        )?;
        Ok(preview)
    }

    /// Apply an operator-confirmed reset: drop every undeliverable row of the abandoned epoch and
    /// let this stream continue at the next epoch with a fresh chain.
    pub(crate) fn apply_local_source_stream_reset(
        &mut self,
        stream: &str,
        expected_fingerprint: &str,
    ) -> Result<SourceStreamResetPreview, RepositoryRuntimeError> {
        // Re-derive everything under the current state. The fingerprint was produced by an earlier
        // preview, and a receiver or collector may have moved the quarantine since then: the
        // comparison below is what fails closed, not the values the caller was shown.
        let preview = self.source_stream_reset_preview(stream)?;
        if preview.fingerprint != expected_fingerprint {
            return Err(RepositoryRuntimeError::SourceStreamResetFingerprintMismatch);
        }
        let previous = self.snapshot.local_source.clone();
        let abandoned_epoch = preview.abandoned_epoch;
        let stream_state = self
            .snapshot
            .local_source
            .streams
            .entry(stream.to_owned())
            .or_default();
        stream_state.epoch = preview.next_epoch;
        stream_state.next_sequence = 0;
        stream_state.previous_segment_hash = None;
        stream_state.pending.clear();
        stream_state.backpressured_records = 0;
        self.snapshot
            .local_source
            .quarantined_streams
            .remove(stream);
        self.snapshot
            .local_source
            .backpressure_gaps
            .retain(|key, _| backpressure_gap_stream(key) != stream);
        if stream == "tombstone" {
            // Marker mappings point at the abandoned epoch. Clearing them makes the next capture
            // re-emit every durable deletion intent in the new tombstone epoch.
            self.snapshot.local_source.deletion_marker_keys.clear();
        }
        if self.snapshot.local_source.replay_window_cursor.as_deref() == Some(stream) {
            self.snapshot.local_source.replay_window_cursor = None;
        }
        self.snapshot.tombstones = self.tombstones.checkpoint();
        let control_payload = serde_json::to_vec(&self.snapshot_for_persistence())
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if control_payload.len() > MAX_RUNTIME_STATE_BYTES {
            self.snapshot.local_source = previous;
            return Err(RepositoryRuntimeError::StateLimitExceeded);
        }
        // The JSON backend keeps the journal inside the control snapshot, so writing that snapshot
        // is the whole transaction; only SQLite has rows to delete alongside it.
        let result = if self.source_journal_is_in_memory() {
            self.storage
                .write(
                    crate::state::history_storage::REPOSITORY_REPLICA_KEY,
                    &control_payload,
                )
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
        } else {
            self.storage
                .discard_source_delivery_journal_stream(
                    stream,
                    abandoned_epoch,
                    preview.next_epoch,
                    preview.journal_pending_segments,
                    preview.journal_pending_bytes,
                    &control_payload,
                )
                .map_err(|error| {
                    if error.is_stream_reset_journal_changed() {
                        RepositoryRuntimeError::SourceStreamResetJournalChanged
                    } else {
                        RepositoryRuntimeError::Storage(error.to_string())
                    }
                })
        };
        if let Err(error) = result {
            self.snapshot.local_source = previous;
            return Err(error);
        }
        Ok(preview)
    }

    /// Whether this node keeps source journal rows only in the control snapshot.
    fn source_journal_is_in_memory(&self) -> bool {
        !self.storage.is_sqlite()
    }
}

fn stream_reset_fingerprint(
    cluster_id: &str,
    source_node_id: &str,
    stream: &str,
    quarantine: &StreamQuarantine,
    preview: &SourceStreamResetPreview,
) -> Result<String, RepositoryRuntimeError> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "cluster_id": cluster_id,
        "source_node_id": source_node_id,
        "stream": stream,
        "quarantined_epoch": quarantine.quarantined_epoch,
        "receiver_watermark": quarantine.receiver_watermark,
        "next_epoch": preview.next_epoch,
        "abandoned_epoch": preview.abandoned_epoch,
        "journal_pending_segments": preview.journal_pending_segments,
        "journal_pending_bytes": preview.journal_pending_bytes,
    }))
    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
