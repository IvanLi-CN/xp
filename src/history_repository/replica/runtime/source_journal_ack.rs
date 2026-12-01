use sha2::{Digest as _, Sha256};

use crate::state::history_storage::SourceDeliveryAttempt;

use super::*;

impl RepositoryReplicaRuntime {
    /// Acknowledge a delivered page together with the terminal stream conflicts that page carried.
    ///
    /// The quarantines are applied to the control snapshot inside the acknowledgement transaction,
    /// so a stream becomes terminal in the same commit that drops the segments the collector
    /// accepted. If the acknowledgement fails, the pre-existing local source state is restored:
    /// the inner rollback snapshots state *after* these entries were applied, so it would otherwise
    /// leave a terminal stream that no commit ever wrote.
    pub(crate) fn acknowledge_with_stream_quarantines(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        quarantines: &[crate::history_sync::StreamQuarantine],
        acknowledged_at_unix_seconds: u64,
        delivery_path: &str,
        attempt: SourceDeliveryAttempt,
    ) -> Result<Vec<String>, RepositoryRuntimeError> {
        let previous_local_source = self.snapshot.local_source.clone();
        let applied = quarantines
            .iter()
            .filter(|quarantine| self.apply_local_source_stream_quarantine_in_memory(quarantine))
            .map(|quarantine| quarantine.stream.clone())
            .collect::<Vec<_>>();
        let result = if applied.is_empty() {
            self.acknowledge_local_source_segments_via_without_hydrating_with_metrics(
                delivered_segments,
                acknowledged_at_unix_seconds,
                delivery_path,
                attempt,
            )
        } else {
            self.acknowledge_local_source_segments_with_control(
                delivered_segments,
                acknowledged_at_unix_seconds,
                delivery_path,
                attempt,
            )
        };
        if let Err(error) = result {
            self.snapshot.local_source = previous_local_source;
            return Err(error);
        }
        Ok(applied)
    }

    pub(crate) fn acknowledge_original_source_page(
        &mut self,
        page: &[RepositoryReplicaSegment],
        at: u64,
        path: &str,
    ) -> Result<(), RepositoryRuntimeError> {
        let identity = page
            .first()
            .ok_or(RepositoryRuntimeError::StateLimitExceeded)?
            .identity
            .clone();
        if page.iter().any(|segment| segment.identity != identity) {
            return Err(RepositoryRuntimeError::Storage(
                "original source page mixes identities".to_owned(),
            ));
        }
        let previous = self.snapshot.clone();
        if self.snapshot.local_source.node_id.is_empty() {
            self.snapshot.local_source.node_id = identity.node_id().as_str().to_owned();
        }
        if let Err(error) =
            self.acknowledge_local_source_segments_via_without_hydrating(page, at, path)
        {
            self.snapshot = previous;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn acknowledge_local_source_segment(
        &mut self,
        delivered_wire: &[u8],
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_segment_inner(delivered_wire, None, None)
    }

    pub(crate) fn acknowledge_local_source_segment_via(
        &mut self,
        delivered_wire: &[u8],
        acknowledged_at_unix_seconds: u64,
        delivery_path: &str,
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_segment_inner(
            delivered_wire,
            Some(acknowledged_at_unix_seconds),
            Some(delivery_path),
        )
    }

    pub(crate) fn acknowledge_local_source_segments_via(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        acknowledged_at_unix_seconds: u64,
        delivery_path: &str,
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_segments_inner(
            delivered_segments,
            Some(acknowledged_at_unix_seconds),
            Some(delivery_path),
            true,
        )
    }

    pub(crate) fn acknowledge_local_source_segments_via_without_hydrating(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        acknowledged_at_unix_seconds: u64,
        delivery_path: &str,
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_segments_inner(
            delivered_segments,
            Some(acknowledged_at_unix_seconds),
            Some(delivery_path),
            false,
        )
    }

    pub(crate) fn acknowledge_local_source_segments_via_without_hydrating_with_metrics(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        acknowledged_at_unix_seconds: u64,
        delivery_path: &str,
        attempt: SourceDeliveryAttempt,
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_segments_inner_with_metrics(
            delivered_segments,
            Some(acknowledged_at_unix_seconds),
            Some(delivery_path),
            false,
            Some(attempt),
            false,
        )
    }

    fn acknowledge_local_source_segment_inner(
        &mut self,
        delivered_wire: &[u8],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_wires_inner(
            &[delivered_wire],
            acknowledged_at_unix_seconds,
            delivery_path,
            true,
            None,
            false,
        )
    }

    fn acknowledge_local_source_segments_with_control(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        acknowledged_at_unix_seconds: u64,
        delivery_path: &str,
        attempt: SourceDeliveryAttempt,
    ) -> Result<(), RepositoryRuntimeError> {
        let delivered_wires = delivered_segments
            .iter()
            .map(|segment| segment.wire.as_slice())
            .collect::<Vec<_>>();
        self.acknowledge_local_source_wires_inner(
            &delivered_wires,
            Some(acknowledged_at_unix_seconds),
            Some(delivery_path),
            false,
            Some(attempt),
            true,
        )
    }

    fn acknowledge_local_source_segments_inner(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        hydrate_after_ack: bool,
    ) -> Result<(), RepositoryRuntimeError> {
        self.acknowledge_local_source_segments_inner_with_metrics(
            delivered_segments,
            acknowledged_at_unix_seconds,
            delivery_path,
            hydrate_after_ack,
            None,
            false,
        )
    }

    fn acknowledge_local_source_segments_inner_with_metrics(
        &mut self,
        delivered_segments: &[RepositoryReplicaSegment],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        hydrate_after_ack: bool,
        source_attempt: Option<SourceDeliveryAttempt>,
        ride_control_state: bool,
    ) -> Result<(), RepositoryRuntimeError> {
        let delivered_wires = delivered_segments
            .iter()
            .map(|segment| segment.wire.as_slice())
            .collect::<Vec<_>>();
        self.acknowledge_local_source_wires_inner(
            &delivered_wires,
            acknowledged_at_unix_seconds,
            delivery_path,
            hydrate_after_ack,
            source_attempt,
            ride_control_state,
        )
    }

    fn acknowledge_local_source_wires_inner(
        &mut self,
        delivered_wires: &[&[u8]],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        hydrate_after_ack: bool,
        source_attempt: Option<SourceDeliveryAttempt>,
        ride_control_state: bool,
    ) -> Result<(), RepositoryRuntimeError> {
        if delivered_wires.is_empty() {
            return Ok(());
        }
        let delivered_wires = delivered_wires
            .iter()
            .copied()
            .filter(|wire| !self.legacy_local_history_backfill_owns_wire(wire))
            .collect::<Vec<_>>();
        if delivered_wires.is_empty() {
            return Ok(());
        }
        let previous_snapshot = self.snapshot.clone();
        for delivered_wire in &delivered_wires {
            match self.remove_local_source_pending_segment(delivered_wire) {
                Ok(true) => {}
                Ok(false) => {
                    // The worker may have released its bounded in-memory replay window before
                    // delivery. The durable journal remains the source of truth for ACKs.
                }
                Err(error) => {
                    self.snapshot = previous_snapshot;
                    return Err(error);
                }
            }
        }
        // The normal hydrated path computes the next rotation point while rebuilding the window.
        // The worker's deferred-hydration path still needs an in-process rotation point, so derive
        // it from the last acknowledged segment without loading another page.
        let replay_stream_cursor = if hydrate_after_ack {
            self.snapshot.local_source.replay_window_cursor.clone()
        } else {
            delivered_wires
                .last()
                .map(|wire| {
                    SignedSegment::from_wire(wire)
                        .map(|segment| segment.canonical().first_cursor().stream().to_owned())
                })
                .transpose()?
        };
        if !hydrate_after_ack && let Some(stream) = replay_stream_cursor.as_ref() {
            self.snapshot.local_source.replay_window_cursor = Some(stream.clone());
        }
        if self.storage.is_sqlite() {
            let ids = delivered_wires
                .iter()
                .map(|wire| hex::encode(Sha256::digest(wire)))
                .collect::<Vec<_>>();
            if hydrate_after_ack {
                if let Err(error) = self.persist_control_state_lazy() {
                    self.snapshot = previous_snapshot;
                    return Err(error);
                }
                if let Err(error) = self
                    .storage
                    .acknowledge_source_delivery_journal_with_cursor(
                        &ids,
                        acknowledged_at_unix_seconds,
                        delivery_path,
                        replay_stream_cursor.as_deref(),
                    )
                    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
                {
                    self.snapshot = previous_snapshot;
                    return Err(error);
                }
                self.mark_delivery_metrics_dirty();
            } else {
                // The journal rows and state row are the durable ACK record. The in-memory
                // replay window is reconstructed by hydration, so this page does not rewrite
                // the full control snapshot unless a terminal decision rides it.
                let control_payload = if ride_control_state {
                    self.snapshot.tombstones = self.tombstones.checkpoint();
                    let payload = serde_json::to_vec(&self.snapshot_for_persistence())
                        .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
                    if payload.len() > super::MAX_RUNTIME_STATE_BYTES {
                        self.snapshot = previous_snapshot;
                        return Err(RepositoryRuntimeError::StateLimitExceeded);
                    }
                    Some(payload)
                } else {
                    None
                };
                let result = match control_payload.as_deref() {
                    Some(payload) => self
                        .storage
                        .acknowledge_source_delivery_journal_with_control_and_metrics(
                            &ids,
                            acknowledged_at_unix_seconds,
                            delivery_path,
                            replay_stream_cursor.as_deref(),
                            payload,
                            source_attempt,
                        ),
                    None => self
                        .storage
                        .acknowledge_source_delivery_journal_with_cursor_and_optional_metrics(
                            &ids,
                            acknowledged_at_unix_seconds,
                            delivery_path,
                            replay_stream_cursor.as_deref(),
                            source_attempt,
                        ),
                };
                if let Err(error) =
                    result.map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
                {
                    self.snapshot = previous_snapshot;
                    return Err(error);
                }
                if control_payload.is_some() {
                    self.control_dirty = false;
                    self.control_flushed_at = Instant::now();
                } else if let Err(error) = self.persist_control_state_lazy() {
                    // The ACK transaction already committed and dropped these rows. Restoring
                    // the pre-ACK snapshot would re-add them to the in-memory window and let
                    // hydration insert acknowledged rows back into the journal.
                    self.mark_delivery_metrics_dirty();
                    return Err(error);
                }
                self.mark_delivery_metrics_dirty();
            }
            if hydrate_after_ack {
                self.hydrate_source_delivery_journal()?;
            }
        } else {
            if let Err(error) = self.persist_control_state() {
                self.snapshot = previous_snapshot;
                return Err(error);
            }
        }
        Ok(())
    }
}
