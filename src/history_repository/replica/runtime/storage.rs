mod rows;
use super::*;

#[path = "storage_source.rs"]
mod storage_source;

// Initial source backfill is complete before this maintenance path runs. Keep the page bounded
// like retention compaction, while avoiding a 32-row page that turns a large existing repository
// into an unnecessarily long serialized rebuild.
const PARTITION_SUMMARY_REBUILD_PAGE_SIZE: usize = 2_048;
// A retention page must be bounded by decoded memory/CPU as well as row count. Large runtime
// payloads otherwise turn one 1024-row page into a 100 MB JSON parse.
const RETENTION_COMPACTION_BYTES: usize = 8 * 1024 * 1024;

impl RepositoryReplicaRuntime {
    pub(crate) fn set_repository_quota_bytes(
        &mut self,
        quota_bytes: u64,
    ) -> Result<(), RepositoryRuntimeError> {
        let mut next = RepositoryCapacity::new(quota_bytes)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        self.refresh_capacity()?;
        next.record_usage(
            self.snapshot.capacity.used_bytes(),
            self.snapshot.capacity.filesystem_available_bytes(),
        )
        .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        let previous = std::mem::replace(&mut self.snapshot.capacity, next);
        if let Err(error) = self.persist_control_state() {
            self.snapshot.capacity = previous;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn compact_repository_payload_page(&self) -> Result<usize, RepositoryRuntimeError> {
        self.storage
            .compact_repository_payload_page()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    const DELIVERY_METRICS_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

    pub(super) fn mark_delivery_metrics_dirty(&mut self) {
        self.delivery_metrics_dirty = true;
    }

    pub(super) fn refresh_delivery_metrics_cache(
        &mut self,
        now_unix_seconds: Option<u64>,
    ) -> Result<(), RepositoryRuntimeError> {
        self.delivery_metrics_cache = if self.uses_sqlite_history() {
            self.storage
                .repository_delivery_metrics_at(now_unix_seconds)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        } else {
            crate::state::history_storage::RepositoryDeliveryMetrics::default()
        };
        self.delivery_metrics_dirty = false;
        self.delivery_metrics_refreshed_at = Instant::now();
        Ok(())
    }

    pub(super) fn refresh_delivery_metrics_cache_if_due(
        &mut self,
        now_unix_seconds: Option<u64>,
    ) -> Result<(), RepositoryRuntimeError> {
        if self.delivery_metrics_dirty
            || self.delivery_metrics_refreshed_at.elapsed()
                >= Self::DELIVERY_METRICS_REFRESH_INTERVAL
        {
            self.refresh_delivery_metrics_cache(now_unix_seconds)?;
        }
        Ok(())
    }

    fn partition_summary_map(
        &self,
    ) -> BTreeMap<(String, u64, String, u32), super::RepositoryPartitionSummary> {
        self.snapshot
            .partition_summaries
            .iter()
            .cloned()
            .map(|summary| {
                (
                    (
                        summary.source_node_id.clone(),
                        summary.source_epoch,
                        summary.stream.clone(),
                        summary.partition,
                    ),
                    summary,
                )
            })
            .collect()
    }

    pub(super) fn reset_partition_summary_cache(&mut self) {
        if self.uses_sqlite_history() {
            self.snapshot.partition_summaries.clear();
            self.snapshot.partition_summary_cursor = None;
            self.snapshot.partition_summaries_complete = false;
            self.snapshot.partition_summary_restart_needed = false;
            self.snapshot.deep_verified_peer_ids.clear();
            self.snapshot.sequence_summary_blocks_complete = false;
        }
    }

    pub(super) fn update_partition_summary_for_record(
        &mut self,
        record: &StoredRecord,
    ) -> Result<(), RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            return Ok(());
        }
        self.snapshot.sequence_summary_blocks_complete = false;
        let incoming = RepositoryHistoryCompactionCursor {
            observed_start_unix_seconds: record.observed_at_unix_seconds,
            source_node_id: record.source_node_id.clone(),
            source_epoch: record.source_epoch,
            stream: record.stream.clone(),
            sequence: record.sequence,
        };
        if !self.snapshot.partition_summaries_complete {
            if self
                .snapshot
                .partition_summary_cursor
                .as_ref()
                .is_some_and(|cursor| {
                    partition_summary_cursor_order(&incoming)
                        <= partition_summary_cursor_order(cursor)
                })
            {
                // Do not discard the scan cursor for a record that arrives behind it.
                // Finish this bounded rebuild, then run one full follow-up so the late row
                // cannot be missed and continuous writes cannot starve the rebuild.
                self.snapshot.partition_summary_restart_needed = true;
            }
            return Ok(());
        }
        if self
            .snapshot
            .partition_summary_cursor
            .as_ref()
            .is_some_and(|cursor| {
                partition_summary_cursor_order(&incoming) <= partition_summary_cursor_order(cursor)
            })
        {
            self.reset_partition_summary_cache();
            return Ok(());
        }
        let mut summaries = self.partition_summary_map();
        super::sync::accumulate_record_partitions(&mut summaries, [record])?;
        self.snapshot.partition_summaries = summaries.into_values().collect();
        self.snapshot.partition_summary_cursor = Some(incoming);
        Ok(())
    }

    /// Rebuild the retained partition summary from bounded SQLite pages. The HTTP summary path
    /// never calls this method, so a slow or malformed historical payload cannot block it.
    pub(crate) fn advance_partition_summary_rebuild_page(
        &mut self,
    ) -> Result<bool, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() || self.snapshot.partition_summaries_complete {
            return Ok(true);
        }
        let started_at = std::time::Instant::now();
        let rows = self
            .storage
            .repository_history_records_for_partition_summary(
                self.snapshot.partition_summary_cursor.as_ref(),
                PARTITION_SUMMARY_REBUILD_PAGE_SIZE,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        let Some(last_row) = rows.last() else {
            if self.snapshot.partition_summary_restart_needed {
                self.snapshot.partition_summary_restart_needed = false;
                self.reset_partition_summary_cache();
                self.persist_control_state_lazy()?;
                tracing::info!("history partition summary rebuild restarted for late records");
                return Ok(false);
            }
            self.snapshot.partition_summaries_complete = true;
            self.persist_control_state_lazy()?;
            tracing::info!(
                elapsed_ms = started_at.elapsed().as_millis() as u64,
                "history partition summary rebuild completed"
            );
            return Ok(true);
        };
        let row_count = rows.len();
        let last_cursor = RepositoryHistoryCompactionCursor::from(last_row);
        let records = match rows
            .into_iter()
            .map(StoredRecord::from_sqlite_row)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "history partition summary rebuild deferred after malformed row"
                );
                return Ok(false);
            }
        };
        let mut summaries = self.partition_summary_map();
        super::sync::accumulate_record_partitions(&mut summaries, records.iter())?;
        self.snapshot.partition_summaries = summaries.into_values().collect();
        self.snapshot.partition_summary_cursor = Some(last_cursor);
        self.persist_control_state_lazy()?;
        tracing::info!(
            rows = row_count,
            page_size = PARTITION_SUMMARY_REBUILD_PAGE_SIZE,
            elapsed_ms = started_at.elapsed().as_millis() as u64,
            complete = false,
            "history partition summary rebuild page committed"
        );
        Ok(false)
    }

    /// Migrate one bounded page of legacy segments after startup. The control snapshot advances
    /// only after the corresponding SQLite rows commit, so an interrupted page is safe to replay.
    pub(crate) fn migrate_legacy_segment_cursor_index_page(
        &mut self,
        limit: usize,
    ) -> Result<bool, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() || self.snapshot.legacy_segment_cursor_index_complete {
            return Ok(true);
        }
        let rows = self
            .storage
            .repository_history_segments_missing_cursor_index(
                self.snapshot
                    .legacy_segment_cursor_index_after_id
                    .as_deref(),
                limit,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        let Some(last_id) = rows.last().map(|row| row.id.clone()) else {
            self.snapshot.legacy_segment_cursor_index_after_id = None;
            self.snapshot.legacy_segment_cursor_index_complete = true;
            self.persist_control_state_lazy()?;
            return Ok(true);
        };
        let segments = rows
            .into_iter()
            .map(StoredSegment::from_sqlite_row)
            .collect::<Result<Vec<_>, _>>()?;
        let indexed_rows = segments
            .iter()
            .map(StoredSegment::sqlite_row)
            .collect::<Result<Vec<_>, _>>()?;
        self.storage
            .upsert_repository_history_segments(&indexed_rows)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        self.snapshot.legacy_segment_cursor_index_after_id = Some(last_id);
        self.persist_control_state_lazy()?;
        Ok(false)
    }

    pub(crate) fn legacy_segment_cursor_index_is_complete(&self) -> bool {
        !self.uses_sqlite_history() || self.snapshot.legacy_segment_cursor_index_complete
    }

    pub(crate) fn require_legacy_segment_cursor_index(&self) -> Result<(), RepositoryRuntimeError> {
        self.legacy_segment_cursor_index_is_complete()
            .then_some(())
            .ok_or(RepositoryRuntimeError::LegacySegmentCursorIndexPending)
    }

    pub(crate) fn migrate_history_to_sqlite(&mut self) -> Result<(), RepositoryRuntimeError> {
        if !self.storage.is_sqlite() || self.snapshot.external_history {
            return Ok(());
        }
        let mutation = RepositoryReplicaMutation {
            target_repository_id: "migration".to_owned(),
            progress_at_unix_seconds: None,
            records: self
                .snapshot
                .records
                .iter()
                .map(StoredRecord::sqlite_row)
                .collect::<Result<Vec<_>, _>>()?,
            tombstones: Vec::new(),
            expired_tombstones: Vec::new(),
            segments: self
                .snapshot
                .segments
                .iter()
                .map(StoredSegment::sqlite_row)
                .collect::<Result<Vec<_>, _>>()?,
            applied_canonical_segments: Vec::new(),
        };
        let mut migrated_snapshot = self.snapshot.clone();
        migrated_snapshot.records.clear();
        migrated_snapshot.segments.clear();
        migrated_snapshot.external_history = true;
        migrated_snapshot.legacy_segment_cursor_index_after_id = None;
        migrated_snapshot.legacy_segment_cursor_index_complete = true;
        let bytes = serde_json::to_vec(&migrated_snapshot)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        if bytes.len() > MAX_RUNTIME_STATE_BYTES {
            return Err(RepositoryRuntimeError::StateLimitExceeded);
        }
        let outcome = self
            .storage
            .commit_repository_replica_mutation(mutation, &bytes)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        self.storage_degraded |= outcome.maintenance_degraded;
        self.snapshot = migrated_snapshot;
        Ok(())
    }

    pub(crate) fn uses_sqlite_history(&self) -> bool {
        self.snapshot.external_history && self.storage.is_sqlite()
    }

    pub(crate) fn partition_summaries_ready(&self) -> bool {
        !self.uses_sqlite_history() || self.snapshot.partition_summaries_complete
    }

    pub(crate) fn sequence_summary_blocks_ready(&self) -> bool {
        self.uses_sqlite_history()
            && self.snapshot.sequence_summary_version == 3
            && self.snapshot.sequence_summary_blocks_complete
    }

    pub(super) fn finish_storage_write<T, E: std::fmt::Display>(
        &mut self,
        result: Result<T, E>,
    ) -> Result<T, RepositoryRuntimeError> {
        match result {
            Ok(value) => {
                self.mark_delivery_metrics_dirty();
                Ok(value)
            }
            Err(error) => {
                let message = error.to_string();
                if self.uses_sqlite_history() && message != "source delivery journal capacity guard"
                {
                    self.storage_degraded = true;
                }
                Err(RepositoryRuntimeError::Storage(message))
            }
        }
    }

    pub(crate) fn stored_segments_page(
        &self,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StoredSegment>, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            let (after_tombstone_rank, after_id, _) =
                storage_source::segment_sync_cursor_parts(after_id);
            let mut segments = self
                .snapshot
                .segments
                .iter()
                .cloned()
                .map(|segment| {
                    (
                        segment_tombstone_rank(&segment),
                        segment_cursor_order(&segment),
                        segment,
                    )
                })
                .collect::<Vec<_>>();
            segments.sort_by(|(left_rank, left_order, _), (right_rank, right_order, _)| {
                (left_rank, left_order).cmp(&(right_rank, right_order))
            });
            let after_order = segments
                .iter()
                .find(|(_, _, segment)| segment.id == after_id)
                .map(|(_, order, _)| order.clone());
            let mut segments = segments
                .into_iter()
                .filter(|(rank, order, _)| {
                    after_order
                        .as_ref()
                        .map_or(*rank >= after_tombstone_rank, |after_order| {
                            (rank, order) > (&after_tombstone_rank, after_order)
                        })
                })
                .map(|(_, _, segment)| segment)
                .collect::<Vec<_>>();
            segments.truncate(limit);
            return Ok(segments);
        }
        let segments = self
            .storage
            .repository_history_segments_page(after_id, limit)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .into_iter()
            .map(StoredSegment::from_sqlite_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(segments)
    }

    pub(crate) fn stored_segment_metadata_page(
        &self,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<super::StoredSegmentMetadata>, RepositoryRuntimeError> {
        self.storage
            .repository_history_segment_metadata_page(after_id, limit)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .into_iter()
            .map(|row| {
                Ok(super::StoredSegmentMetadata {
                    id: row.id,
                    contains_tombstone: row.contains_tombstone,
                })
            })
            .collect()
    }

    pub(crate) fn stored_segments_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<StoredSegment>, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            let requested = ids.iter().collect::<BTreeSet<_>>();
            return Ok(self
                .snapshot
                .segments
                .iter()
                .filter(|segment| requested.contains(&segment.id))
                .cloned()
                .collect());
        }
        self.storage
            .repository_history_segments_by_ids(ids)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .into_iter()
            .map(StoredSegment::from_sqlite_row)
            .collect()
    }

    pub(crate) fn stored_segment_ids_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<String>, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            let requested = ids.iter().collect::<BTreeSet<_>>();
            return Ok(self
                .snapshot
                .segments
                .iter()
                .filter(|segment| requested.contains(&segment.id))
                .map(|segment| segment.id.clone())
                .collect());
        }
        self.storage
            .repository_history_segment_ids_by_ids(ids)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    pub(crate) fn stored_segment_exists(&self, id: &str) -> Result<bool, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            return Ok(self
                .snapshot
                .segments
                .iter()
                .any(|segment| segment.id == id));
        }
        self.storage
            .repository_history_segment_exists(id)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    pub(crate) fn sqlite_records(
        &self,
        subject_node_id: Option<&str>,
        start_unix_seconds: Option<u64>,
        end_unix_seconds: Option<u64>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<StoredRecord>, RepositoryRuntimeError> {
        self.storage
            .repository_history_records(
                subject_node_id,
                start_unix_seconds,
                end_unix_seconds,
                offset,
                limit,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .into_iter()
            .map(StoredRecord::from_sqlite_row)
            .collect()
    }

    pub(crate) fn history_source_stream_max_sequence(
        &self,
        source_node_id: &str,
        source_epoch: u64,
        stream: &str,
    ) -> Result<Option<u64>, RepositoryRuntimeError> {
        if !self.uses_sqlite_history() {
            return Ok(self
                .snapshot
                .records
                .iter()
                .filter(|record| {
                    record.source_node_id == source_node_id
                        && record.source_epoch == source_epoch
                        && record.stream == stream
                })
                .map(|record| record.sequence)
                .max());
        }
        self.storage
            .repository_history_source_stream_max_sequence(source_node_id, source_epoch, stream)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    pub(crate) fn sqlite_records_for_schema(
        &self,
        subject_node_id: Option<&str>,
        schema_id: Option<&str>,
        start_unix_seconds: Option<u64>,
        end_unix_seconds: Option<u64>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<StoredRecord>, RepositoryRuntimeError> {
        self.storage
            .repository_history_records_for_schema(
                subject_node_id,
                schema_id,
                start_unix_seconds,
                end_unix_seconds,
                offset,
                limit,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .into_iter()
            .map(StoredRecord::from_sqlite_row)
            .collect()
    }

    pub(crate) fn incomplete_aggregate_gap(
        &self,
        query: &HistoryQuery,
    ) -> Result<Option<(u64, u64)>, RepositoryRuntimeError> {
        if self.uses_sqlite_history() {
            return self
                .storage
                .repository_history_incomplete_aggregate_range_for_schema(
                    query.subject_node_id(),
                    query.schema_id(),
                    query.range().start_unix_seconds(),
                    query.range().end_unix_seconds(),
                )
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()));
        }
        Ok(retention::incomplete_aggregate_gap(
            self.snapshot.records.iter().filter(|record| {
                query
                    .subject_node_id()
                    .is_none_or(|subject_node_id| record.subject_node_id == subject_node_id)
                    && query
                        .schema_id()
                        .is_none_or(|schema_id| record.schema_id == schema_id)
                    && {
                        let (start, end) = retention::record_time_range(record);
                        start <= query.range().end_unix_seconds()
                            && query.range().start_unix_seconds() <= end
                    }
            }),
        ))
    }
    pub(crate) fn prune_retention(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<(), RepositoryRuntimeError> {
        if self.uses_sqlite_history() {
            return self.prune_sqlite_retention(now_unix_seconds);
        }
        retention::prune_records(
            &mut self.snapshot.records,
            &self.snapshot.gaps,
            now_unix_seconds,
            self.snapshot.cluster_id.as_deref(),
        );
        // Signed wire payloads are only an anti-entropy cache. The two-year contract is carried
        // by compacted canonical SQLite rows; retaining minute-sized wire payloads for that full
        // period would defeat the repository quota before tiering can help.
        let repair_cache_cutoff = now_unix_seconds.saturating_sub(
            super::super::RepositoryRetentionPolicy::default().repair_cache_retention_seconds(),
        );
        self.snapshot
            .segments
            .retain(|segment| segment.closed_at_unix_seconds >= repair_cache_cutoff);
        Ok(())
    }

    pub(crate) fn prune_sqlite_retention(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<(), RepositoryRuntimeError> {
        let policy = super::super::RepositoryRetentionPolicy::default();
        let cutoff = now_unix_seconds.saturating_sub(policy.minute_retention_seconds());
        if !self.retention_maintenance_pending(now_unix_seconds) {
            self.retention_backlog_active = false;
            return Ok(());
        }
        let diagnostic = self.storage.begin_diagnostic(
            HistoryStorageDiagnosticOperation::RetentionPrune,
            "history_repository.retention",
        );
        if self
            .storage
            .has_active_repository_history_export(now_unix_seconds)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
        {
            diagnostic.finish();
            self.retention_backlog_active = true;
            return Ok(());
        }
        if self.snapshot.retention.late_dirty
            && self.snapshot.retention.sweep_generation != self.snapshot.retention.late_generation
        {
            // A late historical segment can belong to a bucket that the current forward
            // sweep has already compacted. Restart this sweep so the bucket sees every row.
            self.snapshot.retention.sweep_generation = self.snapshot.retention.late_generation;
            self.snapshot.retention_compaction_cursor = None;
            self.snapshot.retention_compaction_continuation = None;
        }
        self.retention_backlog_active = true;
        let repair_cache_cutoff =
            now_unix_seconds.saturating_sub(policy.repair_cache_retention_seconds());
        let after = self
            .snapshot
            .retention_compaction_cursor
            .as_ref()
            .map(RepositoryHistoryCompactionCursor::from);
        let (fetched_rows, byte_truncated) = self
            .storage
            .repository_history_records_for_compaction_bounded(
                cutoff,
                after.as_ref(),
                RETENTION_COMPACTION_PAGE_SIZE
                    .saturating_add(RETENTION_COMPACTION_BUCKET_LOOKAHEAD),
                RETENTION_COMPACTION_BYTES,
            )
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        let fetched_row_count = fetched_rows.len();
        if fetched_rows.is_empty() {
            self.snapshot.retention.completed_until = cutoff;
            self.snapshot.retention.next_pass_unix_seconds =
                now_unix_seconds.saturating_add(super::scheduling::RETENTION_PASS_INTERVAL_SECONDS);
            self.snapshot.retention_compaction_cursor = None;
            self.snapshot.retention_compaction_continuation = None;
            let follow_up_sweep = self.snapshot.retention.late_dirty
                && self.snapshot.retention.sweep_generation
                    != self.snapshot.retention.late_generation;
            if !follow_up_sweep {
                self.snapshot.retention.late_dirty = false;
                self.snapshot.retention.sweep_generation = 0;
            }
            self.retention_backlog_active = follow_up_sweep;
            let control_payload = serde_json::to_vec(&self.snapshot_for_persistence())
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            let outcome = self
                .storage
                .prune_repository_history_segments(repair_cache_cutoff, &control_payload)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            self.storage_degraded |= outcome.maintenance_degraded;
            let result = Ok(());
            if result.is_ok() {
                diagnostic.finish();
            }
            return result;
        }
        let mut rows = fetched_rows.clone();
        let mut decoded_rows = match rows
            .iter()
            .cloned()
            .map(StoredRecord::from_sqlite_row)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "history retention deferred after malformed row"
                );
                diagnostic.finish();
                self.retention_backlog_active = true;
                return Ok(());
            }
        };
        let mut has_more = byte_truncated
            || rows.len()
                == RETENTION_COMPACTION_PAGE_SIZE
                    .saturating_add(RETENTION_COMPACTION_BUCKET_LOOKAHEAD);
        if rows.len() > RETENTION_COMPACTION_PAGE_SIZE {
            let page_boundary = rows
                .last()
                .expect("nonempty retention lookahead page")
                .observed_start_unix_seconds;
            let closed_prefix_len = decoded_rows
                .iter()
                .rposition(|record| {
                    retention::compaction_bucket_end(record, now_unix_seconds)
                        .is_none_or(|bucket_end| bucket_end < page_boundary)
                })
                .map_or(0, |index| index + 1);
            rows.truncate(closed_prefix_len);
            decoded_rows.truncate(closed_prefix_len);
        }
        has_more |= rows.len() < fetched_row_count;
        // A page can contain many retention buckets sharing one timestamp. Process that bounded
        // page even when no single bucket reaches the lookahead boundary; the continuation below
        // carries each aggregate independently so the keyset still advances.
        if rows.is_empty() && !fetched_rows.is_empty() {
            rows = fetched_rows.clone();
            has_more = true;
            decoded_rows = rows
                .iter()
                .cloned()
                .map(StoredRecord::from_sqlite_row)
                .collect::<Result<Vec<_>, _>>()?;
        }
        if rows.is_empty() {
            // No closed bucket fits in this bounded lookahead. Retain the cursor and wait for
            // later history rather than creating a partial aggregate or loading an unbounded
            // bucket into memory. The cursor still points at expired rows, so keep the
            // partition-summary barrier closed until retention actually drains.
            diagnostic.finish();
            self.retention_backlog_active = self.snapshot.retention_compaction_cursor.is_some()
                || self.snapshot.retention.late_dirty;
            return Ok(());
        }
        let continuation = self.snapshot.retention_compaction_continuation.clone();
        let continuation_aggregates = continuation
            .map(|continuation| {
                if continuation.aggregates.is_empty() {
                    continuation.aggregate.into_iter().collect()
                } else {
                    continuation.aggregates
                }
            })
            .unwrap_or_default();
        let mut removed_rows = rows.clone();
        removed_rows.extend(
            continuation_aggregates
                .iter()
                .map(StoredRecord::sqlite_row)
                .collect::<Result<Vec<_>, _>>()?,
        );
        let mut records = decoded_rows;
        records.extend(continuation_aggregates);
        let should_continue = rows.len() == fetched_row_count && has_more;
        retention::prune_records(
            &mut records,
            &self.snapshot.gaps,
            now_unix_seconds,
            self.snapshot.cluster_id.as_deref(),
        );
        let retained = records
            .iter()
            .map(StoredRecord::sqlite_row)
            .collect::<Result<Vec<_>, _>>()?;
        let unchanged = removed_rows.len() == retained.len() && {
            let mut removed = removed_rows.iter().collect::<Vec<_>>();
            let mut retained = retained.iter().collect::<Vec<_>>();
            removed.sort_unstable();
            retained.sort_unstable();
            removed == retained
        };
        let next_retention_cursor = rows.last().map(RetentionCompactionCursor::from);
        let next_retention_continuation = if should_continue {
            let boundary = rows
                .last()
                .cloned()
                .map(StoredRecord::from_sqlite_row)
                .transpose()?;
            Some(RetentionCompactionContinuation {
                aggregates: records
                    .iter()
                    .filter(|aggregate| {
                        boundary.as_ref().is_some_and(|boundary| {
                            retention::compaction_bucket_reaches(
                                aggregate,
                                boundary.observed_at_unix_seconds,
                                now_unix_seconds,
                            )
                        })
                    })
                    .cloned()
                    .collect(),
                aggregate: None,
            })
        } else {
            None
        };
        let record_expiry_cutoff = now_unix_seconds.saturating_sub(policy.max_age_seconds());
        let has_expired = unchanged
            && self
                .storage
                .repository_history_has_expired_records(record_expiry_cutoff)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        // Nothing in this page changes: the raw rows are already in their retained form and no
        // expired row exists. Advancing the in-memory sweep cursor and deferring the control
        // snapshot removes a full multi-megabyte SQLite transaction per page; a restart simply
        // replays the bounded sweep from the last persisted cursor.
        if unchanged && !has_expired {
            let outcome = self
                .storage
                .prune_expired_repository_history_segments(repair_cache_cutoff)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
            self.storage_degraded |= outcome.maintenance_degraded;
            self.snapshot.retention_compaction_cursor = next_retention_cursor;
            self.snapshot.retention_compaction_continuation = next_retention_continuation;
            self.retention_backlog_active = has_more || self.snapshot.retention.late_dirty;
            self.persist_control_state_lazy()?;
            diagnostic.finish();
            return Ok(());
        }
        let previous_snapshot = self.snapshot.clone();
        if !unchanged || has_expired {
            self.reset_partition_summary_cache();
        }
        self.snapshot.retention_compaction_cursor = next_retention_cursor;
        self.snapshot.retention_compaction_continuation = next_retention_continuation;
        let control_payload = match serde_json::to_vec(&self.snapshot_for_persistence()) {
            Ok(bytes) if bytes.len() <= super::MAX_RUNTIME_STATE_BYTES => bytes,
            Ok(_) => {
                self.snapshot = previous_snapshot;
                return Err(RepositoryRuntimeError::StateLimitExceeded);
            }
            Err(error) => {
                self.snapshot = previous_snapshot;
                return Err(RepositoryRuntimeError::Storage(error.to_string()));
            }
        };
        let result = self.storage.replace_repository_history_records_and_prune(
            if unchanged { &[] } else { &removed_rows },
            if unchanged { &[] } else { &retained },
            record_expiry_cutoff,
            repair_cache_cutoff,
            &control_payload,
        );
        match result {
            Ok(outcome) => {
                self.storage_degraded |= outcome.maintenance_degraded;
                self.retention_backlog_active = has_more || self.snapshot.retention.late_dirty;
                diagnostic.finish();
                tracing::info!(
                    fetched_rows = fetched_row_count,
                    processed_rows = rows.len(),
                    unchanged,
                    has_more,
                    "history retention page committed"
                );
                Ok(())
            }
            Err(error) => {
                self.snapshot = previous_snapshot;
                self.retention_backlog_active = true;
                self.finish_storage_write::<(), _>(Err(error))
            }
        }
    }

    pub(crate) fn repository_coverage(
        &self,
        subject_node_id: Option<&str>,
    ) -> Result<Option<QueryCoverage>, RepositoryRuntimeError> {
        if self.uses_sqlite_history() {
            return self
                .storage
                .repository_history_coverage(subject_node_id)
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
                .map(|coverage| {
                    Ok(QueryCoverage::new(
                        QueryRange::metadata(
                            coverage.observed_start_unix_seconds,
                            coverage.observed_end_unix_seconds,
                        )?,
                        QueryRange::metadata(
                            coverage.received_start_unix_seconds,
                            coverage.received_end_unix_seconds,
                        )?,
                    ))
                })
                .transpose();
        }
        let observed_start = self
            .snapshot
            .records
            .iter()
            .filter(|record| {
                subject_node_id
                    .is_none_or(|subject_node_id| record.subject_node_id == subject_node_id)
            })
            .map(|record| retention::record_time_range(record).0)
            .min();
        let Some(observed_start) = observed_start else {
            return Ok(None);
        };
        let observed_end = self
            .snapshot
            .records
            .iter()
            .filter(|record| {
                subject_node_id
                    .is_none_or(|subject_node_id| record.subject_node_id == subject_node_id)
            })
            .map(|record| retention::record_time_range(record).1)
            .max()
            .expect("repository coverage had a first record");
        let received_start = self
            .snapshot
            .records
            .iter()
            .filter(|record| {
                subject_node_id
                    .is_none_or(|subject_node_id| record.subject_node_id == subject_node_id)
            })
            .map(record_received_at)
            .min()
            .expect("repository coverage had a first record");
        let received_end = self
            .snapshot
            .records
            .iter()
            .filter(|record| {
                subject_node_id
                    .is_none_or(|subject_node_id| record.subject_node_id == subject_node_id)
            })
            .map(record_received_at)
            .max()
            .expect("repository coverage had a first record");
        Ok(Some(QueryCoverage::new(
            QueryRange::metadata(observed_start, observed_end)
                .expect("record timestamps are ordered"),
            QueryRange::metadata(received_start, received_end)
                .expect("record timestamps are ordered"),
        )))
    }

    pub(crate) fn serialized_snapshot_len(&self) -> Result<u64, RepositoryRuntimeError> {
        serde_json::to_vec(&self.snapshot_for_persistence())
            .map(|bytes| u64::try_from(bytes.len()).unwrap_or(u64::MAX))
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }
}

fn partition_summary_cursor_order(
    cursor: &RepositoryHistoryCompactionCursor,
) -> (u64, &str, u64, &str, u64) {
    (
        cursor.observed_start_unix_seconds,
        cursor.source_node_id.as_str(),
        cursor.source_epoch,
        cursor.stream.as_str(),
        cursor.sequence,
    )
}

pub(super) fn segment_tombstone_rank(segment: &StoredSegment) -> bool {
    SignedSegment::from_wire(&segment.wire).map_or(true, |signed| {
        !signed
            .canonical()
            .records()
            .iter()
            .any(SyncRecord::is_tombstone)
    })
}

fn segment_cursor_order(segment: &StoredSegment) -> (String, u64, String, u64, String) {
    SignedSegment::from_wire(&segment.wire).map_or_else(
        |_| (String::new(), 0, String::new(), 0, segment.id.clone()),
        |signed| {
            let cursor = signed.canonical().first_cursor();
            (
                cursor.source_node_id().to_owned(),
                cursor.source_epoch(),
                cursor.stream().to_owned(),
                cursor.sequence(),
                segment.id.clone(),
            )
        },
    )
}
pub(crate) fn record_received_at(record: &StoredRecord) -> u64 {
    if record.received_at_unix_seconds == 0 {
        record.observed_at_unix_seconds
    } else {
        record.received_at_unix_seconds
    }
}
