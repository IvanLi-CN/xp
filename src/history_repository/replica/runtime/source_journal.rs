use crate::history_sync::SignedSegment;
use crate::state::history_storage::{
    SOURCE_DELIVERY_JOURNAL_PAGE_MAX_SEGMENTS, SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES,
    SourceDeliveryJournalPage, SourceDeliveryJournalRepairProgress, SourceDeliveryJournalRow,
};
use std::collections::BTreeSet;

use super::*;

const MAX_SOURCE_GAPS_PER_REQUEST: usize = 64;
type LocalSourceGapIdentity = (String, u64, String, u64, u64, bool, Option<String>);

#[path = "source_journal_ack.rs"]
mod source_journal_ack;

impl LocalSourceState {
    pub(crate) fn rotate_after_repository_rebuild(&mut self) -> Result<(), RepositoryRuntimeError> {
        // A per-stream reset may already have advanced one stream past the node epoch. The next
        // global epoch must stay above every stream epoch, or that stream would move backwards.
        let highest_stream_epoch = self
            .streams
            .values()
            .map(|state| state.epoch)
            .max()
            .unwrap_or_default();
        let next_epoch = self.epoch.max(highest_stream_epoch);
        if next_epoch != 0 {
            if next_epoch >= i64::MAX as u64 {
                return Err(RepositoryRuntimeError::Storage(
                    "source epoch exhausted".to_owned(),
                ));
            }
            self.epoch = next_epoch + 1;
        }
        self.streams.clear();
        // Quarantines survive a repository rebuild. The rebuild clears the repository's history,
        // not the source delivery journal, so the abandoned stream's rows are still queued.
        // Dropping the entry would re-expose them, and the collector's rejection carries the
        // pre-rotation epoch, which the advanced stream epoch then refuses to re-arm -- an endless
        // retry of the same conflict. Only an operator reset or an epoch change ends quarantines.
        // Keep each quarantined stream's epoch too: without it `stream_epoch` falls back to the
        // rotated node epoch and the reset preview would name the wrong abandoned generation.
        for (stream, quarantine) in &self.quarantined_streams {
            self.streams.insert(
                stream.clone(),
                LocalSourceStreamState {
                    epoch: quarantine.quarantined_epoch,
                    ..LocalSourceStreamState::default()
                },
            );
        }
        self.backpressure_gaps.clear();
        self.backpressure_gap_cursor = None;
        self.replay_window_cursor = None;
        self.deletion_marker_keys.clear();
        self.primary_failure_cycles = 0;
        self.standby_success_cycles = 0;
        self.primary_failure_repository_id = None;
        Ok(())
    }
}

impl RepositoryReplicaRuntime {
    pub(crate) fn normalize_unproven_local_source_gaps(
        &mut self,
    ) -> Result<usize, RepositoryRuntimeError> {
        let source_node_id = self.snapshot.local_source.node_id().unwrap_or_default();
        let source_epoch = self.snapshot.local_source.epoch();
        if source_node_id.is_empty() || source_epoch == 0 {
            return Ok(0);
        }
        let backpressure_gaps = self
            .snapshot
            .local_source
            .backpressure_gaps
            .iter()
            .map(|(key, gap)| {
                (
                    super::backpressure_gap_stream(key).to_owned(),
                    gap.source_epoch,
                    gap.first_sequence,
                    gap.last_sequence,
                )
            })
            .collect::<BTreeSet<_>>();
        let mut changed = 0;
        for gap in &mut self.snapshot.gaps {
            let matches_local_backpressure = gap.permanent
                && gap.reason.is_none()
                && gap.source_node_id == source_node_id
                && backpressure_gaps.contains(&(
                    gap.stream.clone(),
                    gap.source_epoch,
                    gap.first_sequence,
                    gap.last_sequence,
                ));
            if matches_local_backpressure {
                gap.permanent = false;
                changed += 1;
            }
        }
        if changed > 0 {
            self.persist_control_state()?;
        }
        Ok(changed)
    }

    pub(crate) fn finish_source_delivery_capture(
        &mut self,
        journal_ready: bool,
        hydration: Result<(), RepositoryRuntimeError>,
    ) -> Vec<RepositoryReplicaSegment> {
        if let Err(error) = hydration {
            // The journal transaction already committed. Keep durable rows as the source of
            // truth and clear only the in-memory window to avoid recapture.
            tracing::warn!(
                error = %error,
                "source delivery window hydration deferred after commit"
            );
            self.snapshot.local_source.clear_pending();
            return Vec::new();
        }
        if journal_ready {
            self.local_source_pending_segments_page()
        } else {
            Vec::new()
        }
    }

    pub(super) fn source_delivery_journal_has_unloaded_tail(
        &self,
    ) -> Result<bool, RepositoryRuntimeError> {
        let pending_by_stream = self
            .snapshot
            .local_source
            .streams
            .iter()
            .map(|(stream, state)| (stream.clone(), state.pending.len()))
            .collect::<BTreeMap<_, _>>();
        self.storage
            .source_delivery_journal_has_unloaded_tail(
                &pending_by_stream,
                &self
                    .snapshot
                    .local_source
                    .quarantined_streams
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    pub(crate) fn local_source_backpressure_gaps(
        &mut self,
        source_node_id: &str,
    ) -> Vec<RepositoryReplicaGap> {
        self.local_source_gaps_for_segments(source_node_id, &[])
    }

    pub(crate) fn local_source_receiver_repair_gaps(
        &self,
        pending_segments: &[RepositoryReplicaSegment],
        now_unix_seconds: u64,
    ) -> Result<Vec<RepositoryReplicaGap>, RepositoryRuntimeError> {
        let Some(receiver) = self.receiver.as_ref() else {
            return Ok(Vec::new());
        };
        let source_node_id = self.snapshot.local_source.node_id().unwrap_or_default();
        let source_epoch = self.snapshot.local_source.epoch();
        if source_node_id.is_empty() || source_epoch == 0 {
            return Ok(Vec::new());
        }
        let mut seen_streams = BTreeSet::new();
        let mut gaps = Vec::new();
        for segment in pending_segments {
            let signed =
                SignedSegment::from_wire(&segment.wire).map_err(RepositoryRuntimeError::from)?;
            let cursor = signed.canonical().first_cursor();
            if cursor.source_node_id() != source_node_id
                || cursor.source_epoch() != source_epoch
                || cursor.sequence() == 0
                || !seen_streams.insert(cursor.stream().to_owned())
                || receiver
                    .continuous_watermark(cursor)
                    .map_err(RepositoryRuntimeError::from)?
                    .is_some()
            {
                continue;
            }
            let first_missing = self
                .history_source_stream_max_sequence(
                    cursor.source_node_id(),
                    cursor.source_epoch(),
                    cursor.stream(),
                )?
                .and_then(|sequence| sequence.checked_add(1))
                .unwrap_or_default();
            let Some(last_missing) = cursor.sequence().checked_sub(1) else {
                continue;
            };
            if first_missing > last_missing {
                continue;
            }
            gaps.push(RepositoryReplicaGap {
                source_node_id: cursor.source_node_id().to_owned(),
                source_epoch: cursor.source_epoch(),
                stream: cursor.stream().to_owned(),
                first_sequence: first_missing,
                last_sequence: last_missing,
                start_unix_seconds: now_unix_seconds,
                end_unix_seconds: now_unix_seconds,
                permanent: true,
                reason: Some("source_retention_expired".to_owned()),
            });
        }
        Ok(gaps)
    }

    pub(crate) fn local_source_gaps_for_segments(
        &mut self,
        source_node_id: &str,
        pending_segments: &[RepositoryReplicaSegment],
    ) -> Vec<RepositoryReplicaGap> {
        self.local_source_gaps_for_segments_with_additional(source_node_id, pending_segments, &[])
    }

    pub(crate) fn local_source_gaps_for_segments_with_additional(
        &mut self,
        source_node_id: &str,
        pending_segments: &[RepositoryReplicaSegment],
        additional_gaps: &[RepositoryReplicaGap],
    ) -> Vec<RepositoryReplicaGap> {
        // A retained source stream may resume immediately after a durable retention gap. The
        // receiver needs that existing evidence on the first delivery page to advance its
        // chain once; otherwise ordinary source delivery rejects the signed anchor forever.
        let mut retained_anchor_gaps = Vec::new();
        for segment in pending_segments {
            let Some(gap) = self.retained_anchor_gap_for_segment(source_node_id, segment) else {
                continue;
            };
            if retained_anchor_gaps.len() < MAX_SOURCE_GAPS_PER_REQUEST
                && !retained_anchor_gaps.contains(&gap)
            {
                retained_anchor_gaps.push(gap);
            }
        }
        for gap in additional_gaps {
            if gap.source_node_id == source_node_id
                && retained_anchor_gaps.len() < MAX_SOURCE_GAPS_PER_REQUEST
                && !retained_anchor_gaps.contains(gap)
            {
                retained_anchor_gaps.push(gap.clone());
            }
        }
        let keys = self
            .snapshot
            .local_source
            .backpressure_gaps
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        if keys.is_empty() {
            self.snapshot.local_source.backpressure_gap_cursor = None;
            return retained_anchor_gaps;
        }
        // Keep the gap immediately before each pending segment in the bounded page so a receiver
        // can advance its signed chain without waiting for a full rotation of the gap cursor.
        let required_key_for_segment = |segment: &RepositoryReplicaSegment| {
            let signed = SignedSegment::from_wire(&segment.wire).ok()?;
            let cursor = signed.canonical().first_cursor();
            self.snapshot
                .local_source
                .backpressure_gaps
                .iter()
                .find(|(key, gap)| {
                    super::backpressure_gap_stream(key) == cursor.stream()
                        && gap.source_epoch == cursor.source_epoch()
                        && gap.last_sequence.checked_add(1) == Some(cursor.sequence())
                })
                .map(|(key, _)| key.clone())
        };
        let first_required_key = pending_segments.first().and_then(required_key_for_segment);
        let required_keys = pending_segments
            .iter()
            .filter_map(required_key_for_segment)
            .collect::<BTreeSet<_>>();
        let start = self
            .snapshot
            .local_source
            .backpressure_gap_cursor
            .as_ref()
            .and_then(|cursor| keys.iter().position(|key| key == cursor))
            .map_or(0, |index| (index + 1) % keys.len());
        let retained_gap_slots = retained_anchor_gaps.len().min(MAX_SOURCE_GAPS_PER_REQUEST);
        let page_len = keys
            .len()
            .min(MAX_SOURCE_GAPS_PER_REQUEST.saturating_sub(retained_gap_slots));
        let mut selected_keys = Vec::with_capacity(page_len);
        // The worker attaches the gap page to its first segment only. Preserve that segment's
        // predecessor even when many later pending segments contribute lexicographically earlier
        // required gaps.
        if let Some(key) = first_required_key.filter(|key| keys.binary_search(key).is_ok()) {
            selected_keys.push(key);
        }
        for key in required_keys {
            if selected_keys.len() >= page_len {
                break;
            }
            if keys.binary_search(&key).is_ok()
                && !selected_keys.iter().any(|selected| selected == &key)
            {
                selected_keys.push(key);
            }
        }
        for offset in 0..keys.len() {
            if selected_keys.len() >= page_len {
                break;
            }
            let key = &keys[(start + offset) % keys.len()];
            if !selected_keys.iter().any(|selected| selected == key) {
                selected_keys.push(key.clone());
            }
        }
        retained_anchor_gaps
            .into_iter()
            .chain(selected_keys.into_iter().filter_map(|key| {
                self.snapshot
                    .local_source
                    .backpressure_gaps
                    .get(&key)
                    .map(|gap| RepositoryReplicaGap {
                        source_node_id: source_node_id.to_owned(),
                        source_epoch: gap.source_epoch,
                        stream: super::backpressure_gap_stream(&key).to_owned(),
                        first_sequence: gap.first_sequence,
                        last_sequence: gap.last_sequence,
                        start_unix_seconds: gap.start_unix_seconds,
                        end_unix_seconds: gap.end_unix_seconds,
                        // A local delivery backpressure range proves that 101 missed a
                        // predecessor. It does not prove source retention expiry or that every
                        // Ready repository lacks the range; keep it recoverable until that
                        // evidence is authenticated.
                        permanent: false,
                        reason: None,
                    })
            }))
            .collect()
    }

    fn retained_anchor_gap_for_segment(
        &self,
        source_node_id: &str,
        segment: &RepositoryReplicaSegment,
    ) -> Option<RepositoryReplicaGap> {
        let signed = SignedSegment::from_wire(&segment.wire).ok()?;
        let cursor = signed.canonical().first_cursor();
        self.snapshot
            .gaps
            .iter()
            .filter(|gap| {
                gap.permanent
                    && gap.reason.as_deref() == Some("source_retention_expired")
                    && gap.source_node_id == source_node_id
                    && gap.source_node_id == cursor.source_node_id()
                    && gap.source_epoch == cursor.source_epoch()
                    && gap.stream == cursor.stream()
                    && gap.last_sequence.checked_add(1) == Some(cursor.sequence())
            })
            .max_by_key(|gap| (gap.first_sequence, gap.last_sequence))
            .map(|gap| RepositoryReplicaGap {
                source_node_id: gap.source_node_id.clone(),
                source_epoch: gap.source_epoch,
                stream: gap.stream.clone(),
                first_sequence: gap.first_sequence,
                last_sequence: gap.last_sequence,
                start_unix_seconds: gap.start_unix_seconds,
                end_unix_seconds: gap.end_unix_seconds,
                permanent: gap.permanent,
                reason: gap.reason.clone(),
            })
    }

    fn local_source_gap_identities_for_segment(
        &self,
        segment: &RepositoryReplicaSegment,
    ) -> Vec<LocalSourceGapIdentity> {
        let Ok(signed) = SignedSegment::from_wire(&segment.wire) else {
            return Vec::new();
        };
        let cursor = signed.canonical().first_cursor();
        let mut identities = Vec::with_capacity(2);
        if let Some(gap) = self.retained_anchor_gap_for_segment(cursor.source_node_id(), segment) {
            identities.push((
                gap.source_node_id,
                gap.source_epoch,
                gap.stream,
                gap.first_sequence,
                gap.last_sequence,
                gap.permanent,
                gap.reason,
            ));
        }
        if let Some((key, gap)) =
            self.snapshot
                .local_source
                .backpressure_gaps
                .iter()
                .find(|(key, gap)| {
                    super::backpressure_gap_stream(key) == cursor.stream()
                        && gap.source_epoch == cursor.source_epoch()
                        && gap.last_sequence.checked_add(1) == Some(cursor.sequence())
                })
        {
            identities.push((
                cursor.source_node_id().to_owned(),
                gap.source_epoch,
                super::backpressure_gap_stream(key).to_owned(),
                gap.first_sequence,
                gap.last_sequence,
                false,
                None,
            ));
        }
        identities
    }

    pub(crate) fn commit_local_source_gap_page(
        &mut self,
        gaps: &[RepositoryReplicaGap],
    ) -> Result<(), RepositoryRuntimeError> {
        let mut committed_key = None;
        for gap in gaps {
            if let Some((key, _)) =
                self.snapshot
                    .local_source
                    .backpressure_gaps
                    .iter()
                    .find(|(key, candidate)| {
                        super::backpressure_gap_stream(key) == gap.stream
                            && candidate.source_epoch == gap.source_epoch
                            && candidate.first_sequence == gap.first_sequence
                            && candidate.last_sequence == gap.last_sequence
                    })
            {
                committed_key = Some(key.clone());
            }
        }
        if let Some(key) = committed_key {
            self.snapshot.local_source.backpressure_gap_cursor = Some(key);
            self.persist_control_state()?;
        }
        Ok(())
    }

    pub(crate) fn local_source_pending_segments_page(&self) -> Vec<RepositoryReplicaSegment> {
        self.local_source_pending_segments_page_with_budget(256, 1024 * 1024)
    }

    pub(crate) fn local_source_pending_segments_page_with_budget(
        &self,
        max_segments: usize,
        max_wire_bytes: usize,
    ) -> Vec<RepositoryReplicaSegment> {
        let mut streams = self
            .snapshot
            .local_source
            .streams
            .iter()
            .collect::<Vec<_>>();
        let quarantined = &self.snapshot.local_source.quarantined_streams;
        let tombstone = streams
            .iter()
            .find(|(stream, _)| stream.as_str() == "tombstone")
            .copied()
            .filter(|(stream, _)| !quarantined.contains_key(stream.as_str()));
        let mut live_streams = streams
            .drain(..)
            .filter(|(stream, _)| {
                stream.as_str() != "tombstone" && !quarantined.contains_key(stream.as_str())
            })
            .collect::<Vec<_>>();
        live_streams.sort_by_key(|(stream, _)| *stream);
        let start = self
            .snapshot
            .local_source
            .replay_window_cursor
            .as_deref()
            .and_then(|cursor| {
                live_streams
                    .iter()
                    .position(|(stream, _)| stream == &cursor)
            })
            .map_or(0, |index| (index + 1) % live_streams.len().max(1));
        let mut ordered_streams = Vec::with_capacity(live_streams.len() + 1);
        if let Some(tombstone) = tombstone {
            ordered_streams.push(tombstone);
        }
        ordered_streams.extend(
            (0..live_streams.len())
                .map(|offset| live_streams[(start + offset) % live_streams.len()]),
        );
        let mut page = Vec::new();
        let mut wire_bytes = 0_usize;
        let mut offsets = vec![0_usize; ordered_streams.len()];
        // Gap evidence is carried once on the first request. Stop before adding a segment that
        // would require a 65th evidence entry, while retaining the larger page for ordinary
        // segments that do not consume the gap budget.
        let mut gap_identities = BTreeSet::new();
        loop {
            if page.len() == max_segments {
                break;
            }
            let mut added = false;
            for (index, (_, state)) in ordered_streams.iter().enumerate() {
                let Some(pending) = state.pending.get(offsets[index]) else {
                    continue;
                };
                let next_wire_bytes = wire_bytes.saturating_add(pending.wire.len());
                if next_wire_bytes > max_wire_bytes {
                    continue;
                }
                let candidate = RepositoryReplicaSegment {
                    identity: pending.identity.clone(),
                    wire: pending.wire.clone(),
                };
                let candidate_gap_identities =
                    self.local_source_gap_identities_for_segment(&candidate);
                let new_gap_count = candidate_gap_identities
                    .iter()
                    .filter(|identity| !gap_identities.contains(*identity))
                    .count();
                if gap_identities.len().saturating_add(new_gap_count) > MAX_SOURCE_GAPS_PER_REQUEST
                {
                    continue;
                }
                wire_bytes = next_wire_bytes;
                offsets[index] += 1;
                gap_identities.extend(candidate_gap_identities);
                page.push(candidate);
                added = true;
                if page.len() == max_segments {
                    break;
                }
            }
            if !added {
                break;
            }
        }
        page
    }

    pub(crate) fn clear_local_source_pending_window(&mut self) {
        if self.storage.is_sqlite() {
            self.snapshot.local_source.clear_pending();
        }
    }

    /// Whether a remote collector permanently rejected a source stream. Quarantined streams must
    /// not be selected for delivery until the operator resets them.
    pub(crate) fn local_source_stream_quarantined(&self, stream: &str) -> bool {
        self.snapshot
            .local_source
            .quarantined_streams
            .contains_key(stream)
    }

    /// Streams a collector rejected permanently. Capture must skip their producer rows without
    /// consuming the local buffers that still hold the only copy of those observations.
    pub(crate) fn local_source_quarantined_streams(&self) -> BTreeSet<String> {
        self.snapshot
            .local_source
            .quarantined_streams
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn hydrate_source_delivery_journal(
        &mut self,
    ) -> Result<bool, RepositoryRuntimeError> {
        self.hydrate_source_delivery_journal_with_budget(
            SOURCE_DELIVERY_JOURNAL_PAGE_MAX_SEGMENTS,
            SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES,
        )
    }

    pub(crate) fn hydrate_source_delivery_journal_with_budget(
        &mut self,
        max_segments: usize,
        max_wire_bytes: usize,
    ) -> Result<bool, RepositoryRuntimeError> {
        if !self.storage.is_sqlite() {
            return Ok(true);
        }
        // A quarantined stream's rows never leave the journal until an operator reset, so they must
        // not keep a stale in-memory window alive: that window suppresses rebuilding the bounded
        // page for every stream that could still drain.
        let quarantined = self
            .snapshot
            .local_source
            .quarantined_streams
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let excluded = |stream: &str| quarantined.iter().any(|name| name == stream);
        let had_pending_window = self
            .snapshot
            .local_source
            .streams
            .iter()
            .any(|(stream, state)| !state.pending.is_empty() && !excluded(stream));
        let pending_window_segments = self
            .snapshot
            .local_source
            .streams
            .iter()
            .filter(|(stream, _)| !excluded(stream))
            .map(|(_, state)| state.pending.len())
            .sum::<usize>();
        let pending_window_wire_bytes = self
            .snapshot
            .local_source
            .streams
            .iter()
            .filter(|(stream, _)| !excluded(stream))
            .flat_map(|(_, state)| state.pending.iter())
            .map(|segment| segment.wire.len())
            .sum::<usize>();
        let legacy_rows = self
            .snapshot
            .local_source
            .streams
            .iter()
            // A quarantined stream's rows are already durable and can never be delivered, so
            // re-inserting them only spends the journal's capacity guard on data that will never
            // leave. Keep them out of the hydration sweep.
            .filter(|(stream, _)| !excluded(stream))
            .flat_map(|(_, state)| state.pending.iter())
            .map(|segment| SourceDeliveryJournalRow {
                id: segment.id.clone(),
                stream: super::stream_for_wire(&segment.wire),
                closed_at_unix_seconds: segment.closed_at_unix_seconds,
                identity: segment.identity.clone(),
                wire: segment.wire.clone(),
            })
            .collect::<Vec<_>>();
        if !legacy_rows.is_empty() {
            self.storage
                .restore_source_delivery_journal(&legacy_rows)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        }
        // Keep an unacknowledged replay page stable across failed delivery cycles. A new page is
        // selected only after ACK removes the current window, which preserves source ordering and
        // prevents a transient collector failure from rotating past an unresolved sequence gap.
        if had_pending_window
            && pending_window_segments <= SOURCE_DELIVERY_JOURNAL_PAGE_MAX_SEGMENTS
            && pending_window_wire_bytes <= SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES
        {
            let summary = self
                .storage
                .source_delivery_journal_summary()
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            if summary.order_repairing {
                self.snapshot.local_source.clear_pending();
                return Ok(false);
            }
            return Ok(true);
        }
        // A legacy snapshot may contain an unbounded pre-journal queue. It has already been
        // copied into SQLite above, so drop the oversized in-memory copy before rebuilding a
        // bounded replay window.
        if had_pending_window {
            self.snapshot.local_source.clear_pending();
        }
        if !legacy_rows.is_empty() {
            self.snapshot.local_source.clear_pending();
        }
        let stream_names = self
            .snapshot
            .local_source
            .streams
            .keys()
            .cloned()
            .chain(
                super::KNOWN_SCHEMAS
                    .iter()
                    .filter_map(|(schema, _)| super::source_stream_for_schema(schema))
                    .map(ToOwned::to_owned),
            )
            .collect::<BTreeSet<_>>();
        // Keep the in-memory replay window bounded. Acknowledgement removes the durable head
        // before calling this method again, so the next page entry slides into the window on the
        // following delivery tick without loading an unbounded backlog into the control snapshot.
        let stream_names = stream_names
            .into_iter()
            .chain(std::iter::once("tombstone".to_owned()))
            .collect::<Vec<_>>();
        // Quarantined streams are terminal: their rows stay durable but must never occupy the
        // replay window or a delivery page, otherwise every page fails on the same stream again.
        // Apply the exclusion before the head budget is spent, so a terminal stream cannot shrink
        // the page available to the streams that can still drain.
        let quarantined = self
            .snapshot
            .local_source
            .quarantined_streams
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let stream_names = stream_names
            .into_iter()
            .filter(|stream| !quarantined.iter().any(|name| name == stream))
            .collect::<Vec<_>>();
        let stream_heads = self
            .storage
            .source_delivery_journal_stream_heads(&stream_names, max_segments, max_wire_bytes)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        let head_wire_bytes = stream_heads.iter().map(|row| row.wire.len()).sum::<usize>();
        let (rows, order_repairing) = match self
            .storage
            .source_delivery_journal_page_with_budget(
                max_segments.saturating_sub(stream_heads.len()),
                max_wire_bytes.saturating_sub(head_wire_bytes),
                &quarantined,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        {
            SourceDeliveryJournalPage::Ready(rows) => (rows, false),
            SourceDeliveryJournalPage::Repairing => (Vec::new(), true),
        };
        if order_repairing {
            return Ok(false);
        }
        let max_epoch = self
            .storage
            .source_delivery_journal_max_epoch()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        // A control snapshot can be lost while the delivery journal survives. Start new source
        // records in a fresh epoch so the replayed journal and new observations cannot reuse a
        // cursor range. The durable epoch metadata is advanced by the next normal checkpoint.
        if self.snapshot.local_source.epoch == 0
            && let Some(max_epoch) = max_epoch
        {
            let next_epoch = max_epoch
                .checked_add(1)
                .filter(|epoch| *epoch <= i64::MAX as u64)
                .ok_or(RepositoryRuntimeError::StateLimitExceeded)?;
            self.snapshot.local_source.epoch = next_epoch.max(1);
            if let Some(row) = rows.first().or_else(|| stream_heads.first()) {
                self.snapshot.local_source.node_id = row.identity.node_id().as_str().to_owned();
            }
        }
        let next_replay_stream = stream_heads
            .iter()
            .rev()
            .find(|row| row.stream != "tombstone")
            .map(|row| row.stream.clone());
        for row in rows.into_iter().chain(stream_heads) {
            let stream = row.stream;
            let segment = StoredSegment {
                id: row.id,
                closed_at_unix_seconds: row.closed_at_unix_seconds,
                identity: row.identity,
                wire: row.wire,
            };
            if self
                .snapshot
                .local_source
                .streams
                .values()
                .any(|state| state.pending.iter().any(|pending| pending.id == segment.id))
            {
                continue;
            }
            self.snapshot
                .local_source
                .streams
                .entry(stream)
                .or_default()
                .pending
                .push_back(segment);
        }
        // A completed ACK rotates the bounded window in-process as well as across restarts. Keep
        // the cursor at the last stream selected for the new window so a hot stream cannot starve
        // later streams while the durable journal still contains their tails.
        self.snapshot.local_source.replay_window_cursor = next_replay_stream;
        Ok(true)
    }

    pub(super) fn local_source_pending_window_within_budget(&self) -> bool {
        let pending_segments = self
            .snapshot
            .local_source
            .streams
            .values()
            .map(|stream| stream.pending.len())
            .sum::<usize>();
        let pending_wire_bytes = self
            .snapshot
            .local_source
            .streams
            .values()
            .flat_map(|stream| stream.pending.iter())
            .map(|segment| segment.wire.len())
            .sum::<usize>();
        pending_segments <= SOURCE_DELIVERY_JOURNAL_PAGE_MAX_SEGMENTS
            && pending_wire_bytes <= SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES
    }

    pub(crate) fn snapshot_for_persistence(&self) -> RepositoryReplicaSnapshot {
        let mut snapshot = self.snapshot.clone();
        if self.storage.is_sqlite() {
            snapshot.local_source.clear_pending();
        }
        snapshot
    }

    pub(crate) fn source_delivery_status(
        &self,
        now_unix_seconds: u64,
        storage_degraded: bool,
        filesystem_available_bytes: u64,
    ) -> Result<SourceDeliveryStatus, RepositoryRuntimeError> {
        self.source_delivery_status_with_caller(
            now_unix_seconds,
            storage_degraded,
            filesystem_available_bytes,
            "history_repository.source_delivery_status",
        )
    }

    pub(crate) fn source_delivery_status_with_caller(
        &self,
        now_unix_seconds: u64,
        storage_degraded: bool,
        filesystem_available_bytes: u64,
        caller_class: &'static str,
    ) -> Result<SourceDeliveryStatus, RepositoryRuntimeError> {
        let summary = if self.storage.is_sqlite() {
            self.storage
                .source_delivery_journal_summary_with_caller(caller_class)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        } else {
            crate::state::history_storage::SourceDeliveryJournalSummary {
                pending_segments: 0,
                pending_bytes: 0,
                oldest: None,
                last_acknowledged_at: None,
                last_delivery_path: None,
                order_repairing: false,
                capacity_suspended: false,
            }
        };
        let oldest_pending_age_seconds = summary
            .oldest
            .as_ref()
            .map(|row| now_unix_seconds.saturating_sub(row.closed_at_unix_seconds));
        let oldest_pending_cursor = summary.oldest.as_ref().and_then(|row| {
            SignedSegment::from_wire(&row.wire).ok().map(|segment| {
                let cursor = segment.canonical().first_cursor();
                format!(
                    "{}/{}/{}/{}",
                    cursor.source_node_id(),
                    cursor.source_epoch(),
                    cursor.stream(),
                    cursor.sequence()
                )
            })
        });
        let quarantined_streams = self
            .snapshot
            .local_source
            .quarantined_streams
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let state = if storage_degraded || !self.storage.is_sqlite() {
            "journal_unavailable"
        } else if filesystem_available_bytes < 256 * 1024 * 1024 {
            "source_storage_guard"
        } else if summary.order_repairing {
            "journal_order_repairing"
        } else if !quarantined_streams.is_empty() {
            // Report the terminal state before the capacity guard: quarantined rows are excluded
            // from admission precisely so they cannot pause capture, yet they can still hold the
            // journal above the passive threshold. Leading with the guard would hide the one state
            // the operator has to act on.
            "stream_quarantined"
        } else if summary.capacity_suspended {
            "journal_capacity_guard"
        } else if summary.pending_segments == 0 {
            "idle"
        } else {
            "backlogged"
        };
        Ok(SourceDeliveryStatus {
            state: state.to_owned(),
            pending_segments: summary.pending_segments,
            pending_bytes: summary.pending_bytes,
            quarantined_streams,
            oldest_pending_cursor,
            oldest_pending_age_seconds,
            last_acknowledged_at: summary.last_acknowledged_at,
            last_delivery_path: summary.last_delivery_path,
        })
    }

    pub(crate) fn repair_source_delivery_journal_order_page(
        &mut self,
    ) -> Result<SourceDeliveryJournalRepairProgress, RepositoryRuntimeError> {
        if !self.storage.is_sqlite() {
            return Ok(SourceDeliveryJournalRepairProgress {
                processed: 0,
                completed: true,
            });
        }
        self.storage
            .repair_source_delivery_journal_order_page()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    pub(crate) fn repair_source_delivery_journal_order_pages(
        &mut self,
        max_pages: usize,
    ) -> Result<SourceDeliveryJournalRepairProgress, RepositoryRuntimeError> {
        let mut processed = 0_usize;
        for _ in 0..max_pages.max(1) {
            let progress = self.repair_source_delivery_journal_order_page()?;
            processed = processed.saturating_add(progress.processed);
            if progress.completed || progress.processed == 0 {
                return Ok(SourceDeliveryJournalRepairProgress {
                    processed,
                    completed: progress.completed,
                });
            }
        }
        Ok(SourceDeliveryJournalRepairProgress {
            processed,
            completed: false,
        })
    }

    pub(crate) fn persist_control_state_with_journal(
        &mut self,
        journal_rows: &[SourceDeliveryJournalRow],
        target_repository_ids: &[String],
    ) -> Result<(), RepositoryRuntimeError> {
        self.snapshot.tombstones = self.tombstones.checkpoint();
        let bytes = serde_json::to_vec(&self.snapshot_for_persistence())
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if bytes.len() > MAX_RUNTIME_STATE_BYTES {
            return Err(RepositoryRuntimeError::StateLimitExceeded);
        }
        let result = self.storage.append_source_delivery_journal_and_control(
            journal_rows,
            &bytes,
            target_repository_ids,
        );
        self.finish_storage_write(result)
    }
}
