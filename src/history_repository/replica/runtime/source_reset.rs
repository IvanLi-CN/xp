use super::super::{
    MAX_RUNTIME_STATE_BYTES, RepositoryReplicaRuntime, RepositoryRuntimeError,
    SourceStreamResetPreview,
};
use super::backpressure_gap_stream;
use crate::history_sync::StreamQuarantine;
use sha2::{Digest as _, Sha256};

impl RepositoryReplicaRuntime {
    /// Persist a collector-reported terminal stream conflict. The stream keeps its unacknowledged
    /// rows as evidence, stops capturing new records, and waits for an explicit reset.
    pub(crate) fn record_local_source_stream_quarantine(
        &mut self,
        quarantine: &StreamQuarantine,
    ) -> Result<bool, RepositoryRuntimeError> {
        if quarantine.source_node_id != self.snapshot.local_source.node_id().unwrap_or_default() {
            return Ok(false);
        }
        if self
            .snapshot
            .local_source
            .quarantined_streams
            .get(&quarantine.stream)
            .is_some_and(|existing| *existing == *quarantine)
        {
            return Ok(false);
        }
        self.snapshot
            .local_source
            .quarantined_streams
            .insert(quarantine.stream.clone(), quarantine.clone());
        self.persist_control_state()?;
        Ok(true)
    }

    pub(crate) fn source_stream_reset_preview(
        &self,
        stream: &str,
    ) -> Result<SourceStreamResetPreview, RepositoryRuntimeError> {
        let Some(quarantine) = self.snapshot.local_source.quarantined_stream(stream) else {
            return Err(RepositoryRuntimeError::Storage(format!(
                "source stream is not quarantined: {stream}"
            )));
        };
        let summary = self
            .storage
            .source_delivery_journal_summary()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        Ok(SourceStreamResetPreview {
            stream: stream.to_owned(),
            abandoned_epoch: quarantine.quarantined_epoch,
            receiver_watermark: quarantine.receiver_watermark,
            // The collector's quarantine names the epoch it will accept. Never regress below the
            // local epoch: a lost snapshot may already have advanced it past the collector.
            next_epoch: self
                .snapshot
                .local_source
                .stream_epoch(stream)
                .saturating_add(1)
                .max(quarantine.next_epoch),
            journal_pending_segments: summary.pending_segments,
            journal_pending_bytes: summary.pending_bytes,
            fingerprint: stream_reset_fingerprint(
                self.snapshot.cluster_id.as_deref().unwrap_or_default(),
                self.snapshot.local_source.node_id().unwrap_or_default(),
                stream,
                quarantine,
                self.snapshot.local_source.stream_epoch(stream),
            )?,
        })
    }

    /// Apply an operator-confirmed reset: drop every undeliverable row of the abandoned epoch and
    /// let this stream continue at the next epoch with a fresh chain.
    pub(crate) fn apply_local_source_stream_reset(
        &mut self,
        stream: &str,
        expected_fingerprint: &str,
    ) -> Result<SourceStreamResetPreview, RepositoryRuntimeError> {
        let preview = self.source_stream_reset_preview(stream)?;
        if preview.fingerprint != expected_fingerprint {
            return Err(RepositoryRuntimeError::Storage(
                "source stream reset fingerprint does not match the current state".to_owned(),
            ));
        }
        let previous = self.snapshot.local_source.clone();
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
        if let Err(error) = self
            .storage
            .discard_source_delivery_journal_stream(stream, &control_payload)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
        {
            self.snapshot.local_source = previous;
            return Err(error);
        }
        Ok(preview)
    }
}

fn stream_reset_fingerprint(
    cluster_id: &str,
    source_node_id: &str,
    stream: &str,
    quarantine: &StreamQuarantine,
    current_epoch: u64,
) -> Result<String, RepositoryRuntimeError> {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "cluster_id": cluster_id,
        "source_node_id": source_node_id,
        "stream": stream,
        "quarantined_epoch": quarantine.quarantined_epoch,
        "receiver_watermark": quarantine.receiver_watermark,
        "next_epoch": quarantine.next_epoch,
        "current_epoch": current_epoch,
    }))
    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
