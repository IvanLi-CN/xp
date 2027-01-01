use super::*;

pub(in crate::state::history_repository::replica) fn below_source_low_space_guard(
    available_bytes: u64,
) -> bool {
    available_bytes < crate::state::history_storage::SOURCE_DELIVERY_LOW_SPACE_GUARD_BYTES
}

pub(super) fn is_journal_capacity_guard_error(error: &RepositoryRuntimeError) -> bool {
    matches!(
        error,
        RepositoryRuntimeError::Storage(message)
            if message.contains("source delivery journal capacity guard")
    )
}

impl RepositoryReplicaRuntime {
    /// Streams a terminal quarantine owns. Their rows can only leave through an explicit operator
    /// reset, so they must never suspend capture for the remaining streams.
    fn quarantined_journal_streams(&self) -> Vec<String> {
        self.snapshot
            .local_source
            .quarantined_streams
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn source_delivery_capture_paused(&self) -> Result<bool, RepositoryRuntimeError> {
        if !self.storage.is_sqlite() {
            return Ok(false);
        }
        let summary = self
            .storage
            .source_delivery_journal_summary()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        // Match insert_journal_rows(): physical hard-cap rejection checks total rows including
        // quarantined streams, so pause immediately once the total cap is reached.
        if summary.pending_segments
            >= crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS
            || summary.pending_bytes
                >= crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_BYTES
        {
            return Ok(true);
        }
        if let Some((cap_segments, cap_bytes)) =
            self.snapshot.local_source.hard_cap_rejection_watermark
            && summary.pending_segments >= cap_segments
            && summary.pending_bytes >= cap_bytes
        {
            return Ok(true);
        }
        let quarantined = self.quarantined_journal_streams();
        let (pending_segments, pending_bytes) = if quarantined.is_empty() {
            (summary.pending_segments, summary.pending_bytes)
        } else {
            self.storage
                .source_delivery_journal_usage_excluding(&quarantined)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        };
        let at_suspend_threshold = pending_segments.saturating_mul(100)
            >= crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS.saturating_mul(
                usize::try_from(
                    crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_SUSPEND_PERCENT,
                )
                .unwrap_or(80),
            )
            || pending_bytes.saturating_mul(100)
                >= crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_BYTES.saturating_mul(
                    u64::try_from(
                        crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_SUSPEND_PERCENT,
                    )
                    .unwrap_or(80),
                );
        if at_suspend_threshold {
            return Ok(true);
        }
        // The durable flag may have been raised while quarantined rows were the only reason.
        if quarantined.is_empty() && summary.capacity_suspended {
            return Ok(true);
        }
        let available = self
            .storage
            .available_bytes()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        Ok(below_source_low_space_guard(available))
    }

    pub(super) fn ensure_source_delivery_capacity(
        &self,
        defer_journal: bool,
    ) -> Result<(), RepositoryRuntimeError> {
        if defer_journal || !self.storage.is_sqlite() {
            return Ok(());
        }
        let quarantined = self.quarantined_journal_streams();
        // A durable suspension raised by quarantined rows alone must not stop a stream the operator
        // has not abandoned. Re-derive admission from live usage without those rows; the write path
        // still enforces the physical hard cap over all rows.
        if !quarantined.is_empty() {
            let (segments, bytes) = self
                .storage
                .source_delivery_journal_usage_excluding(&quarantined)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            if segments >= crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS
                || bytes >= crate::state::history_storage::SOURCE_DELIVERY_JOURNAL_MAX_BYTES
            {
                return Err(RepositoryRuntimeError::Storage(
                    "source delivery journal capacity guard".to_owned(),
                ));
            }
            return Ok(());
        }
        if self
            .storage
            .source_delivery_journal_capacity_suspended()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        {
            return Err(RepositoryRuntimeError::Storage(
                "source delivery journal capacity guard".to_owned(),
            ));
        }
        Ok(())
    }

    pub(super) fn persist_source_journal_rows(
        &mut self,
        rows: &[SourceDeliveryJournalRow],
        persist: bool,
        ready_repositories: &[String],
    ) -> Result<(), RepositoryRuntimeError> {
        if persist {
            self.persist_control_state_with_journal(rows, ready_repositories)?;
        } else {
            let result = self.storage.append_source_delivery_journal(rows);
            self.finish_storage_write(result)?;
        }
        self.snapshot.local_source.hard_cap_rejection_watermark = None;
        Ok(())
    }

    pub(super) fn record_source_journal_hard_cap_rejection(&mut self) {
        if let Ok(summary) = self.storage.source_delivery_journal_summary() {
            self.snapshot.local_source.hard_cap_rejection_watermark =
                Some((summary.pending_segments, summary.pending_bytes));
        }
    }
}
