use super::*;

pub(crate) const RETENTION_PASS_INTERVAL_SECONDS: u64 = 24 * 60 * 60;

pub(crate) type RetentionCursorKey = (u64, String, u64, String, u64);
pub(crate) type RetentionProgressToken = (Option<RetentionCursorKey>, bool, u64, u64, u64);

#[derive(Default)]
pub(super) struct RepositorySchedulingState {
    pub(super) historical_ingest_at: Option<Instant>,
    #[cfg(test)]
    pub(super) sequence_summary_tail_min_age_override: Option<u64>,
    initial_sources_attempted: BTreeSet<String>,
}

impl RepositoryReplicaRuntime {
    pub(crate) fn select_initial_history_source_peer_ids(
        &mut self,
        peer_progress: Vec<(String, u64)>,
        local_node_id: &str,
        limit: usize,
    ) -> Vec<String> {
        let mut peers = peer_progress
            .into_iter()
            .filter(|(node_id, _)| node_id != local_node_id)
            .collect::<Vec<_>>();
        let eligible = peers
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<BTreeSet<_>>();
        let attempted = &mut self.scheduling.initial_sources_attempted;
        attempted.retain(|id| eligible.contains(id));
        if attempted.len() == eligible.len() {
            attempted.clear();
        }
        peers.sort_by(|(left_id, left_progress), (right_id, right_progress)| {
            left_progress
                .cmp(right_progress)
                .then_with(|| left_id.cmp(right_id))
        });
        // Each pending source gets one attempt per sweep, including failures. Progress
        // orders a sweep but cannot let unavailable low-progress peers monopolize it.
        // This process-local schedule never advances a durable checkpoint or ACK.
        peers
            .into_iter()
            .filter(|(id, _)| !attempted.contains(id))
            .take(limit)
            .map(|(id, _)| id)
            .collect()
    }

    pub(crate) fn note_initial_history_source_attempt(&mut self, node_id: &str) {
        self.scheduling
            .initial_sources_attempted
            .insert(node_id.to_owned());
    }

    pub(crate) fn prepare_for_replication(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<(), RepositoryRuntimeError> {
        // Query and catch-up paths advance at most one rebuild page; the five-second maintenance
        // worker drains a bounded slice instead (see `prepare_for_replication_with_rebuild_pages`).
        self.prepare_for_replication_with_rebuild_pages(now_unix_seconds, 1)
    }

    pub(crate) fn prepare_for_replication_with_rebuild_pages(
        &mut self,
        now_unix_seconds: u64,
        rebuild_pages: usize,
    ) -> Result<(), RepositoryRuntimeError> {
        if self.derived_maintenance_deferred() {
            return Ok(());
        }
        // Advance bounded pages inside a local two-second slice, while the coalesced control
        // snapshot keeps the progress write off the hot path. A page that cannot advance (for
        // example a malformed payload) stops the slice instead of re-reading the same rows.
        // A retention backlog rewrites retained rows and invalidates the summary cache; rebuilding
        // while it drains would restart from the durable cursor on every changed page. Let
        // retention catch up first, then rebuild the cache once. The cursor is durable, so a
        // restart cannot clear the barrier merely by losing process-local state.
        if self.retention_maintenance_pending(now_unix_seconds) {
            self.retention_backlog_active = true;
        }
        if !self.retention_backlog_active {
            let rebuild_started = std::time::Instant::now();
            let mut last_cursor = self.snapshot.partition_summary_cursor.clone();
            for _ in 0..rebuild_pages.min(16) {
                if rebuild_started.elapsed() >= Duration::from_secs(2) {
                    break;
                }
                if self.advance_partition_summary_rebuild_page()? {
                    break;
                }
                if self.snapshot.partition_summary_cursor == last_cursor {
                    break;
                }
                last_cursor = self.snapshot.partition_summary_cursor.clone();
            }
        }
        self.advance_sequence_summary_block_rebuild_slice(1)?;
        self.rebuild_if_stale(now_unix_seconds)?;
        self.prune_retention(now_unix_seconds)
    }

    pub(crate) fn retention_maintenance_pending(&self, now_unix_seconds: u64) -> bool {
        let policy = super::super::RepositoryRetentionPolicy::default();
        let cutoff = now_unix_seconds.saturating_sub(policy.minute_retention_seconds());
        let due = cutoff > self.snapshot.retention.completed_until
            && now_unix_seconds >= self.snapshot.retention.next_pass_unix_seconds;
        self.snapshot.retention_compaction_cursor.is_some()
            || self.snapshot.retention.late_dirty
            || due
    }

    pub(crate) fn retention_progress_token(&self) -> RetentionProgressToken {
        let cursor = |cursor: &RetentionCompactionCursor| {
            (
                cursor.observed_start_unix_seconds,
                cursor.source_node_id.clone(),
                cursor.source_epoch,
                cursor.stream.clone(),
                cursor.sequence,
            )
        };
        (
            self.snapshot
                .retention_compaction_cursor
                .as_ref()
                .map(cursor),
            self.snapshot.retention.late_dirty,
            self.snapshot.retention.late_generation,
            self.snapshot.retention.sweep_generation,
            self.snapshot.retention.completed_until,
        )
    }

    pub(crate) fn derived_maintenance_deferred(&mut self) -> bool {
        if self
            .scheduling
            .historical_ingest_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
        {
            return true;
        }
        // Consume the expired window before a bounded maintenance attempt. New historical
        // commits may start the next window, but cannot postpone this attempt indefinitely.
        self.scheduling.historical_ingest_at = None;
        false
    }

    pub(super) fn note_historical_ingest<'a>(
        &mut self,
        wires: impl IntoIterator<Item = &'a [u8]>,
        now: u64,
    ) {
        // Only a committed historical page opens a window. Keep its original deadline
        // until maintenance consumes it, even when more historical pages keep arriving.
        if self.scheduling.historical_ingest_at.is_none()
            && wires.into_iter().any(|wire| {
                SignedSegment::from_wire(wire).is_ok_and(|segment| {
                    segment
                        .canonical()
                        .closed_at_unix_seconds()
                        .saturating_add(15 * 60)
                        < now
                })
            })
        {
            self.scheduling.historical_ingest_at = Some(Instant::now());
        }
    }
}
