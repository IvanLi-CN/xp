use super::{RepositoryReplicaRuntime, RepositoryRuntimeError};

/// Upper bound for one v3 summary response. Blocks are only included for explicit
/// deep-verification requests, and a repository with dozens of minute streams can legitimately
/// retain a few thousand 4096-sequence blocks inside the three-day window. The previous 1024
/// bound made v3 publication unreachable, so the metadata was rebuilt forever without ever being
/// served. Keep the bound below the 2 MiB direct-response limit: a block is roughly 300–400 bytes
/// of JSON because its hash is serialized as 32 numbers.
pub(crate) const MAX_SEQUENCE_SUMMARY_BLOCKS: usize = 4096;
const CANONICAL_PAYLOAD_DIGEST_REVISION: u8 = 1;
/// A dirty active tail is rebuilt at most once per this many seconds. This is a
/// throttle, not a last-write quiet window: the insert trigger does not rewrite dirty_at.
#[cfg(not(test))]
const SEQUENCE_SUMMARY_TAIL_MIN_AGE_SECONDS: u64 = 60;
#[cfg(test)]
const SEQUENCE_SUMMARY_TAIL_MIN_AGE_SECONDS: u64 = 0;

#[cfg(test)]
mod tests;

impl RepositoryReplicaRuntime {
    pub(crate) fn replication_summary_for_version(
        &self,
        after_segment_id: Option<&str>,
        deep_verification: bool,
        requested_version: Option<u8>,
    ) -> Result<super::RepositoryReplicaSummary, RepositoryRuntimeError> {
        self.replication_summary_for_version_for_source(
            after_segment_id,
            deep_verification,
            requested_version,
            None,
        )
    }

    pub(crate) fn replication_summary_for_version_for_source(
        &self,
        after_segment_id: Option<&str>,
        deep_verification: bool,
        requested_version: Option<u8>,
        source_node_id: Option<&str>,
    ) -> Result<super::RepositoryReplicaSummary, RepositoryRuntimeError> {
        self.replication_summary_for_version_for_source_with_revision(
            after_segment_id,
            deep_verification,
            requested_version,
            source_node_id,
            None,
        )
    }

    pub(crate) fn replication_summary_for_version_for_source_with_revision(
        &self,
        after_segment_id: Option<&str>,
        deep_verification: bool,
        requested_version: Option<u8>,
        source_node_id: Option<&str>,
        source_summary_revision: Option<&str>,
    ) -> Result<super::RepositoryReplicaSummary, RepositoryRuntimeError> {
        let mut summary = self.replication_summary_after_for_source_with_revision(
            after_segment_id,
            deep_verification,
            source_node_id,
            source_summary_revision,
        )?;
        if requested_version != Some(3) {
            summary.summary_version = 1;
            summary.sequence_blocks.clear();
            summary.partitions_included = source_node_id.is_none()
                && deep_verification
                && after_segment_id.is_none()
                && self.partition_summaries_ready();
        }
        Ok(summary)
    }

    #[cfg(test)]
    pub(crate) fn advance_sequence_summary_block_rebuild_page(
        &mut self,
    ) -> Result<bool, RepositoryRuntimeError> {
        self.advance_sequence_summary_block_rebuild_slice(16)
    }

    pub(crate) fn advance_sequence_summary_block_rebuild_slice(
        &mut self,
        block_limit: usize,
    ) -> Result<bool, RepositoryRuntimeError> {
        #[cfg(test)]
        let tail_min_age_seconds = self
            .scheduling
            .sequence_summary_tail_min_age_override
            .unwrap_or(SEQUENCE_SUMMARY_TAIL_MIN_AGE_SECONDS);
        #[cfg(not(test))]
        let tail_min_age_seconds = SEQUENCE_SUMMARY_TAIL_MIN_AGE_SECONDS;
        self.advance_sequence_summary_block_rebuild_slice_with_min_age(
            block_limit,
            tail_min_age_seconds,
        )
    }

    fn advance_sequence_summary_block_rebuild_slice_with_min_age(
        &mut self,
        block_limit: usize,
        tail_min_age_seconds: u64,
    ) -> Result<bool, RepositoryRuntimeError> {
        // The background worker releases the replica mutex between slices. Keep the
        // ordinary page API for explicit bounded maintenance and resource workloads.
        if block_limit == 0 {
            return Ok(false);
        }
        if self.uses_sqlite_history() {
            let mut metadata_changed = false;
            if self.snapshot.sequence_summary_version != 3 {
                self.snapshot.sequence_summary_blocks_complete = false;
                self.snapshot.sequence_summary_version = 3;
                self.snapshot.deep_verified_peer_ids.clear();
                metadata_changed = true;
            }
            if self.snapshot.sequence_summary_digest_revision < CANONICAL_PAYLOAD_DIGEST_REVISION {
                self.storage
                    .mark_all_repository_history_sequence_summary_blocks_dirty()
                    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
                self.snapshot.sequence_summary_blocks_complete = false;
                self.snapshot.sequence_summary_digest_revision = CANONICAL_PAYLOAD_DIGEST_REVISION;
                self.snapshot.deep_verified_peer_ids.clear();
                metadata_changed = true;
            }
            if metadata_changed {
                self.persist_control_state_lazy()?;
            }
        }
        if !self.uses_sqlite_history() || self.snapshot.sequence_summary_blocks_complete {
            if !self.uses_sqlite_history() {
                return Ok(true);
            }
            let dirty = self
                .storage
                .repository_history_dirty_sequence_summary_blocks(1)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            if dirty.is_empty() {
                return Ok(true);
            }
            self.snapshot.sequence_summary_blocks_complete = false;
        }
        if !self.snapshot.sequence_summary_migration_complete {
            let (blocks, cursor, complete) = self
                .storage
                .repository_history_sequence_summary_migration_page(
                    self.snapshot.sequence_summary_migration_cursor.as_ref(),
                    4096,
                )
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            self.storage
                .mark_repository_history_sequence_summary_blocks_dirty(&blocks)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            self.snapshot.sequence_summary_migration_cursor = cursor;
            self.snapshot.sequence_summary_migration_complete = complete;
            self.persist_control_state_lazy()?;
            return Ok(false);
        }
        let dirty = self
            .storage
            .repository_history_rebuildable_sequence_summary_blocks(
                block_limit.min(16),
                tail_min_age_seconds,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if dirty.is_empty() {
            let remaining = self
                .storage
                .repository_history_dirty_sequence_summary_blocks(1)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            self.snapshot.sequence_summary_blocks_complete = remaining.is_empty();
            if self.snapshot.sequence_summary_blocks_complete {
                self.persist_control_state()?;
            } else {
                self.persist_control_state_lazy()?;
            }
            return Ok(true);
        }
        for (source_node_id, source_epoch, stream, block_index) in dirty {
            if let Err(error) = self
                .storage
                .rebuild_repository_history_sequence_summary_block(
                    &source_node_id,
                    source_epoch,
                    &stream,
                    block_index,
                )
            {
                tracing::warn!(
                    %error,
                    source_node_id,
                    source_epoch,
                    stream,
                    block_index,
                    "sequence summary block rebuild deferred"
                );
                return Ok(false);
            }
        }
        // Publish completion on the page that commits the last dirty block. Waiting for a
        // subsequent empty page starves v3 publication when each tick follows another write.
        // The worker still owns the replica lock, and each digest transaction has committed.
        self.snapshot.sequence_summary_blocks_complete = self
            .storage
            .repository_history_dirty_sequence_summary_blocks(1)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .is_empty();
        if self.snapshot.sequence_summary_blocks_complete {
            self.persist_control_state()?;
        } else {
            self.persist_control_state_lazy()?;
        }
        Ok(self.snapshot.sequence_summary_blocks_complete)
    }

    pub(crate) fn sequence_summary_blocks(
        &self,
    ) -> Result<(Vec<super::RepositorySequenceBlockSummary>, bool), RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            return Ok((Vec::new(), true));
        }
        if self.snapshot.sequence_summary_blocks_complete
            && !self
                .storage
                .repository_history_dirty_sequence_summary_blocks(1)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
                .is_empty()
        {
            return Ok((Vec::new(), false));
        }
        let (blocks, complete) = self
            .storage
            .repository_history_sequence_summary_blocks_bounded(MAX_SEQUENCE_SUMMARY_BLOCKS + 1)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if !complete {
            return Ok((Vec::new(), false));
        }
        let blocks = blocks
            .into_iter()
            .take(MAX_SEQUENCE_SUMMARY_BLOCKS)
            .map(|block| super::RepositorySequenceBlockSummary {
                source_node_id: block.source_node_id,
                source_epoch: block.source_epoch,
                stream: block.stream,
                block_index: block.block_index,
                first_sequence: block.first_sequence,
                last_sequence: block.last_sequence,
                hash: block.digest,
                record_count: block.record_count,
            })
            .collect();
        Ok((blocks, complete))
    }
}
