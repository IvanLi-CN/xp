use super::{
    ReplicaCursor, ReplicaFreshness, ReplicaRecord, ReplicaRecordKey, TombstoneLedger,
    TombstoneLedgerCheckpoint,
};
use crate::{
    history_sync::{
        Acceptance, CanonicalSegment, Cursor, ProtocolError, SegmentReceiver,
        SegmentReceiverCheckpoint, SignedSegment, SyncRecord,
    },
    state::{
        history_repository::identity::RepositoryNodeIdentity,
        history_repository::{
            HistoryStorage,
            control::{HistoryWriteAvailability, RepositoryCapacity},
            query::{
                HistoryQuery, QueryCandidate, QueryCoverage, QueryGap, QueryPlan, QueryRange,
                QuerySelector,
            },
        },
        history_storage::{
            HistoryStorageDiagnosticOperation, REPOSITORY_REPLICA_KEY, RepositoryExpiredTombstone,
            RepositoryHistoryCompactionCursor, RepositoryHistoryRecordRow,
            RepositoryHistorySegmentRow, RepositoryHistoryTombstone, RepositoryReplicaMutation,
        },
    },
};
use local_history_backfill::LocalHistoryBackfillInFlight;
use paths::PeerDirectPathState;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use source::LocalSourceState;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};
mod error;
mod prefix_recovery;
#[cfg(test)]
#[path = "runtime/prefix_recovery_tests.rs"]
mod prefix_recovery_tests;
mod source_metrics;
pub(crate) use prefix_recovery::{PrefixRecoveryBundle, PrefixRecoveryPlan};
mod retention_reopen;
mod retention_state;
mod status;
mod summary_repair;
pub(crate) use backfill::{
    RepositoryTieredBackfillRecord, tiered_backfill_record_bytes, validate_tiered_backfill_cursor,
};
pub(crate) use error::RepositoryRuntimeError;
pub(crate) use initial_peer::{
    InitialPeerBackfillCheckpoint, InitialPeerRecoveryPreview, InitialPeerRetainedAnchorStream,
    InitialPeerTieredHandoff, RetainedAnchorCheckpointUpdate,
};
pub(crate) use receive::{PendingRepositoryMutation, source_stream_for_schema};
pub(crate) use repair_batch::{
    RepositoryRepairBatch, RepositoryReplicaSegment, RepositoryRetainedStreamBoundary,
};
use status::SourceDeliveryStatus;
pub(crate) use status::{RepositoryRuntimeStatus, SourceStreamResetPreview};
pub(crate) use status::{SummaryRepairDiagnostic, SummaryRepairResult};
pub(crate) use summary_repair::SummaryRepairDiagnosticUpdate;
pub(crate) use sync::RepositoryReplicaGap;
/// Non-critical control state (maintenance cursors and delivery observability) is coalesced so
/// a large repository does not rewrite the whole snapshot on every worker tick. Critical
/// commits (capture, receive, tombstones, gaps and backfill checkpoints) still persist
/// immediately, and a crash only replays bounded idempotent maintenance work.
#[cfg(not(test))]
const CONTROL_PERSIST_INTERVAL: Duration = Duration::from_secs(300);
/// Tests observe every bounded maintenance step through the durable store, so the coalescing
/// window collapses to zero there; production still coalesces maintenance and observability.
#[cfg(test)]
const CONTROL_PERSIST_INTERVAL: Duration = Duration::ZERO;
impl RepositoryReplicaRuntime {
    /// Persist non-critical control state on the bounded coalescing interval. Callers that
    /// change durability-critical state must keep using [`Self::persist_control_state`].
    pub(super) fn persist_control_state_lazy(&mut self) -> Result<(), RepositoryRuntimeError> {
        self.control_dirty = true;
        if self.control_flushed_at.elapsed() >= self.control_persist_interval() {
            return self.persist_control_state();
        }
        Ok(())
    }
    /// Flush maintenance/observability progress after its coalescing window.
    pub(crate) fn flush_control_state_if_due(&mut self) -> Result<(), RepositoryRuntimeError> {
        if self.control_dirty
            && self.control_flushed_at.elapsed() >= self.control_persist_interval()
        {
            return self.persist_control_state();
        }
        Ok(())
    }
    fn control_persist_interval(&self) -> Duration {
        #[cfg(test)]
        if let Some(interval) = self.control_persist_interval_override {
            return interval;
        }
        CONTROL_PERSIST_INTERVAL
    }
}

const MAX_RUNTIME_STATE_BYTES: usize = 16 * 1024 * 1024;
// A continuation is persisted in the 16 MiB control snapshot. Keep its bounded per-bucket
// aggregate state comfortably below that limit even when source records approach their payload
// budget. The worker runs every five seconds, so the page must also be large enough to keep up
// with a busy repository instead of leaving the seven-day raw window permanently backlogged.
const RETENTION_COMPACTION_PAGE_SIZE: usize = 1024;
const RETENTION_COMPACTION_BUCKET_LOOKAHEAD: usize = 32;
const REPLICATION_SEGMENT_PAGE_SIZE: usize = 256;
const MAX_QUERY_RESPONSE_BYTES: usize = 256 * 1024;
const TOMBSTONE_HORIZON_SECONDS: u64 = 2 * 365 * 24 * 60 * 60;
pub(crate) const KNOWN_SCHEMAS: [(&str, u32); 9] = [
    ("runtime.v1", 1),
    ("path_health.v1", 1),
    ("traffic.v1", 1),
    ("connections.v1", 1),
    ("ip_usage.v1", 1),
    (crate::uptime_monitor::UPTIME_HISTORY_SCHEMA, 1),
    (crate::resource_monitoring::RESOURCE_HISTORY_SCHEMA, 1),
    (
        crate::tcp_connection_history::TCP_CONNECTION_HISTORY_SCHEMA,
        1,
    ),
    ("tombstone.v1", 1),
];
type LocalHistoryBackfillStreamState = BTreeMap<String, (u64, Option<[u8; 32]>)>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositorySyncReceipt {
    acknowledgement: RepositoryWatermark,
    #[serde(skip_serializing_if = "Option::is_none")]
    gap: Option<RepositoryGap>,
    unknown_schema_records: usize,
    history_write_availability: HistoryWriteAvailability,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tombstone_acknowledgements: Vec<RepositoryTombstoneAcknowledgement>,
}

impl RepositorySyncReceipt {
    pub(crate) fn tombstone_acknowledgements(&self) -> &[RepositoryTombstoneAcknowledgement] {
        &self.tombstone_acknowledgements
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoryTombstoneAcknowledgement {
    key: super::ReplicaRecordKey,
    repository_id: String,
}

impl RepositoryTombstoneAcknowledgement {
    pub(crate) fn repository_id(&self) -> &str {
        &self.repository_id
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoryWatermark {
    source_node_id: String,
    source_epoch: u64,
    stream: String,
    sequence: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoryGap {
    requested: RepositoryWatermark,
    earliest_available: RepositoryWatermark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoryHistoryRecord {
    observed_at_unix_seconds: u64,
    source_node_id: String,
    source_epoch: u64,
    stream: String,
    sequence: u64,
    subject_node_id: String,
    observer_node_id: String,
    schema_id: String,
    schema_version: u32,
    #[serde(with = "base64_bytes")]
    record_key: Vec<u8>,
    #[serde(with = "base64_bytes")]
    payload: Vec<u8>,
    tombstone: bool,
}

impl RepositoryHistoryRecord {
    pub(crate) fn observed_at_unix_seconds(&self) -> u64 {
        self.observed_at_unix_seconds
    }

    pub(crate) fn schema_id(&self) -> &str {
        &self.schema_id
    }

    pub(crate) fn payload(&self) -> &[u8] {
        &self.payload
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoryHistoryQueryResponse {
    #[serde(flatten)]
    plan: QueryPlan,
    records: Vec<RepositoryHistoryRecord>,
    records_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_page_cursor: Option<String>,
}

impl RepositoryHistoryQueryResponse {
    pub(crate) fn plan(&self) -> &QueryPlan {
        &self.plan
    }

    pub(crate) fn records(&self) -> &[RepositoryHistoryRecord] {
        &self.records
    }

    pub(crate) fn records_truncated(&self) -> bool {
        self.records_truncated
    }

    pub(crate) fn next_page_cursor(&self) -> Option<&str> {
        self.next_page_cursor.as_deref()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LocalQueryMetadata {
    observed_start_unix_seconds: u64,
    observed_end_unix_seconds: u64,
    clock_skew_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepositoryPartitionSummary {
    pub(crate) source_node_id: String,
    pub(crate) source_epoch: u64,
    pub(crate) stream: String,
    pub(crate) partition: u32,
    pub(crate) first_sequence: u64,
    pub(crate) last_sequence: u64,
    pub(crate) hash: [u8; 32],
    pub(crate) record_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepositorySequenceBlockSummary {
    pub(crate) source_node_id: String,
    pub(crate) source_epoch: u64,
    pub(crate) stream: String,
    pub(crate) block_index: u64,
    pub(crate) first_sequence: u64,
    pub(crate) last_sequence: u64,
    pub(crate) hash: [u8; 32],
    pub(crate) record_count: u64,
}

impl LocalQueryMetadata {
    pub(crate) fn current_window(now_unix_seconds: u64) -> Self {
        Self {
            observed_start_unix_seconds: now_unix_seconds.saturating_sub(5 * 60),
            observed_end_unix_seconds: now_unix_seconds,
            clock_skew_seconds: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoryReplicaSnapshot {
    #[serde(default)]
    cluster_id: Option<String>,
    #[serde(default)]
    receiver: Option<SegmentReceiverCheckpoint>,
    #[serde(default)]
    tombstones: TombstoneLedgerCheckpoint,
    #[serde(default)]
    records: Vec<StoredRecord>,
    #[serde(default)]
    segments: Vec<StoredSegment>,
    /// Versioned marker for history held in the SQLite row store instead of this control blob.
    #[serde(default)]
    external_history: bool,
    #[serde(default)]
    gaps: Vec<StoredGap>,
    #[serde(default)]
    prefix_recoveries: Vec<prefix_recovery::PrefixRecoveryEvidence>,
    #[serde(default)]
    history_truncated: bool,
    #[serde(default)]
    capacity: RepositoryCapacity,
    #[serde(default)]
    last_verified_unix_seconds: Option<u64>,
    #[serde(default)]
    last_anti_entropy_unix_seconds: Option<u64>,
    #[serde(default)]
    last_deep_verification_unix_seconds: Option<u64>,
    #[serde(default)]
    last_dynamic_relay_attempt_unix_seconds: Option<u64>,
    #[serde(default)]
    local_source: LocalSourceState,
    #[serde(default)]
    peer_direct_paths: BTreeMap<String, PeerDirectPathState>,
    #[serde(default)]
    collector_failure_cycles: BTreeMap<String, u8>,
    #[serde(default)]
    source_last_received_unix_seconds: BTreeMap<String, u64>,
    #[serde(default)]
    tombstone_acknowledgement_cursor: Option<ReplicaRecordKey>,
    #[serde(default)]
    #[serde(rename = "relay_segment_offsets")]
    relay_segment_cursors: BTreeMap<String, RelaySegmentCursor>,
    #[serde(default)]
    replication_peer_offset: usize,
    #[serde(default)]
    deep_verified_peer_ids: BTreeSet<String>,
    #[serde(default)]
    local_history_backfill_completed: bool,
    #[serde(default)]
    local_history_backfill_cursor: Option<String>,
    #[serde(default)]
    local_history_backfill_epoch: u64,
    #[serde(default)]
    local_history_backfill_stream_state: LocalHistoryBackfillStreamState,
    #[serde(default)]
    local_history_backfill_inflight: Option<LocalHistoryBackfillInFlight>,
    #[serde(default)]
    legacy_segment_cursor_index_after_id: Option<String>,
    #[serde(default)]
    legacy_segment_cursor_index_complete: bool,
    /// Peer imports are checkpointed outside the raw history rows. A failed first-repository
    /// catch-up can therefore resume the signed import chain rather than replaying page zero
    /// with a forked cursor.
    #[serde(default)]
    initial_peer_backfills: BTreeMap<String, InitialPeerBackfillCheckpoint>,
    #[serde(default)]
    summary_repair_diagnostics: BTreeMap<String, SummaryRepairDiagnostic>,
    #[serde(default)]
    retention_compaction_cursor: Option<RetentionCompactionCursor>,
    #[serde(default)]
    retention_compaction_continuation: Option<RetentionCompactionContinuation>,
    #[serde(default)]
    retention: retention_state::RetentionSweepState,
    #[serde(default)]
    partition_summaries: Vec<RepositoryPartitionSummary>,
    #[serde(default)]
    partition_summary_cursor: Option<RepositoryHistoryCompactionCursor>,
    #[serde(default)]
    partition_summaries_complete: bool,
    #[serde(default)]
    partition_summary_restart_needed: bool,
    #[serde(default)]
    sequence_summary_blocks_complete: bool,
    #[serde(default)]
    sequence_summary_version: u8,
    /// Revision of the canonical payload algorithm used for v3 sequence block digests.
    /// A zero value is predecessor state and causes one bounded rebuild of existing blocks.
    #[serde(default)]
    sequence_summary_digest_revision: u8,
    #[serde(default)]
    sequence_summary_migration_cursor: Option<RepositoryHistoryCompactionCursor>,
    #[serde(default)]
    sequence_summary_migration_complete: bool,
}
impl Default for RepositoryReplicaSnapshot {
    fn default() -> Self {
        Self {
            cluster_id: None,
            receiver: None,
            tombstones: TombstoneLedger::new(TOMBSTONE_HORIZON_SECONDS).checkpoint(),
            records: Vec::new(),
            segments: Vec::new(),
            external_history: false,
            gaps: Vec::new(),
            prefix_recoveries: Vec::new(),
            history_truncated: false,
            capacity: RepositoryCapacity::default(),
            last_verified_unix_seconds: None,
            last_anti_entropy_unix_seconds: None,
            last_deep_verification_unix_seconds: None,
            last_dynamic_relay_attempt_unix_seconds: None,
            local_source: LocalSourceState::default(),
            peer_direct_paths: BTreeMap::new(),
            collector_failure_cycles: BTreeMap::new(),
            source_last_received_unix_seconds: BTreeMap::new(),
            tombstone_acknowledgement_cursor: None,
            relay_segment_cursors: BTreeMap::new(),
            replication_peer_offset: 0,
            deep_verified_peer_ids: BTreeSet::new(),
            local_history_backfill_completed: false,
            local_history_backfill_cursor: None,
            local_history_backfill_epoch: 0,
            local_history_backfill_stream_state: BTreeMap::new(),
            local_history_backfill_inflight: None,
            legacy_segment_cursor_index_after_id: None,
            legacy_segment_cursor_index_complete: false,
            initial_peer_backfills: BTreeMap::new(),
            summary_repair_diagnostics: BTreeMap::new(),
            retention_compaction_cursor: None,
            retention_compaction_continuation: None,
            retention: retention_state::RetentionSweepState::default(),
            partition_summaries: Vec::new(),
            partition_summary_cursor: None,
            partition_summaries_complete: false,
            partition_summary_restart_needed: false,
            sequence_summary_blocks_complete: false,
            sequence_summary_version: 0,
            sequence_summary_digest_revision: 0,
            sequence_summary_migration_cursor: None,
            sequence_summary_migration_complete: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredRecord {
    observed_at_unix_seconds: u64,
    #[serde(default)]
    received_at_unix_seconds: u64,
    source_node_id: String,
    source_epoch: u64,
    stream: String,
    sequence: u64,
    subject_node_id: String,
    observer_node_id: String,
    schema_id: String,
    schema_version: u32,
    record_key: Vec<u8>,
    payload: Vec<u8>,
    tombstone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredSegment {
    id: String,
    #[serde(default)]
    closed_at_unix_seconds: u64,
    identity: RepositoryNodeIdentity,
    wire: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredSegmentMetadata {
    id: String,
    contains_tombstone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum RelaySegmentCursor {
    LegacyOffset(usize),
    NextSegmentId(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredGap {
    #[serde(default)]
    source_node_id: String,
    #[serde(default)]
    source_epoch: u64,
    #[serde(default)]
    stream: String,
    #[serde(default)]
    first_sequence: u64,
    #[serde(default)]
    last_sequence: u64,
    start_unix_seconds: u64,
    end_unix_seconds: u64,
    permanent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetentionCompactionCursor {
    observed_start_unix_seconds: u64,
    source_node_id: String,
    source_epoch: u64,
    stream: String,
    sequence: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetentionCompactionContinuation {
    #[serde(default)]
    aggregates: Vec<StoredRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aggregate: Option<StoredRecord>,
}

impl From<&RetentionCompactionCursor> for RepositoryHistoryCompactionCursor {
    fn from(cursor: &RetentionCompactionCursor) -> Self {
        Self {
            observed_start_unix_seconds: cursor.observed_start_unix_seconds,
            source_node_id: cursor.source_node_id.clone(),
            source_epoch: cursor.source_epoch,
            stream: cursor.stream.clone(),
            sequence: cursor.sequence,
        }
    }
}

impl From<&RepositoryHistoryRecordRow> for RetentionCompactionCursor {
    fn from(row: &RepositoryHistoryRecordRow) -> Self {
        Self {
            observed_start_unix_seconds: row.observed_start_unix_seconds,
            source_node_id: row.source_node_id.clone(),
            source_epoch: row.source_epoch,
            stream: row.stream.clone(),
            sequence: row.sequence,
        }
    }
}

pub(crate) struct RepositoryReplicaRuntime {
    storage: HistoryStorage,
    snapshot: RepositoryReplicaSnapshot,
    receiver: Option<SegmentReceiver>,
    tombstones: TombstoneLedger,
    storage_degraded: bool,
    delivery_metrics_cache: crate::state::history_storage::RepositoryDeliveryMetrics,
    delivery_metrics_dirty: bool,
    delivery_metrics_refreshed_at: Instant,
    scheduling: scheduling::RepositorySchedulingState,
    control_dirty: bool,
    control_flushed_at: Instant,
    retention_backlog_active: bool,
    #[cfg(test)]
    control_persist_interval_override: Option<Duration>,
    #[cfg(test)]
    capacity_override: Option<(u64, u64)>,
}

impl std::fmt::Debug for RepositoryReplicaRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RepositoryReplicaRuntime")
            .field("cluster_id", &self.snapshot.cluster_id)
            .field("records", &self.snapshot.records.len())
            .finish()
    }
}

impl RepositoryReplicaRuntime {
    pub(crate) fn load(storage: HistoryStorage) -> Result<Self, RepositoryRuntimeError> {
        let snapshot: RepositoryReplicaSnapshot = storage
            .read(REPOSITORY_REPLICA_KEY)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            .unwrap_or_default();
        let receiver = match (&snapshot.cluster_id, snapshot.receiver.clone()) {
            (Some(cluster_id), Some(checkpoint)) => Some(SegmentReceiver::from_checkpoint(
                cluster_id.clone(),
                known_schemas(),
                checkpoint,
            )?),
            _ => None,
        };
        let tombstones = TombstoneLedger::from_checkpoint(snapshot.tombstones.clone())?;
        let mut runtime = Self {
            storage,
            snapshot,
            receiver,
            tombstones,
            storage_degraded: false,
            delivery_metrics_cache:
                crate::state::history_storage::RepositoryDeliveryMetrics::default(),
            delivery_metrics_dirty: true,
            delivery_metrics_refreshed_at: Instant::now(),
            scheduling: scheduling::RepositorySchedulingState::default(),
            control_dirty: false,
            control_flushed_at: Instant::now(),
            retention_backlog_active: false,
            #[cfg(test)]
            control_persist_interval_override: None,
            #[cfg(test)]
            capacity_override: None,
        };
        if let Err(error) = runtime.migrate_history_to_sqlite() {
            if runtime.snapshot.external_history || !runtime.storage.degrade_to_json() {
                return Err(error);
            }
            tracing::warn!(
                error = %error,
                "repository history migration failed; continuing with JSON history"
            );
        }
        if runtime.uses_sqlite_history()
            && runtime
                .storage
                .repository_history_record_count()
                .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
                == 0
        {
            runtime.snapshot.partition_summaries.clear();
            runtime.snapshot.partition_summary_cursor = None;
            runtime.snapshot.partition_summaries_complete = true;
        }
        runtime.hydrate_source_delivery_journal()?;
        runtime.refresh_delivery_metrics_cache(None)?;
        Ok(runtime)
    }

    pub(crate) fn empty(storage: HistoryStorage) -> Self {
        Self {
            storage,
            snapshot: RepositoryReplicaSnapshot::default(),
            receiver: None,
            tombstones: TombstoneLedger::new(TOMBSTONE_HORIZON_SECONDS),
            storage_degraded: false,
            delivery_metrics_cache:
                crate::state::history_storage::RepositoryDeliveryMetrics::default(),
            delivery_metrics_dirty: false,
            delivery_metrics_refreshed_at: Instant::now(),
            scheduling: scheduling::RepositorySchedulingState::default(),
            control_dirty: false,
            control_flushed_at: Instant::now(),
            retention_backlog_active: false,
            #[cfg(test)]
            control_persist_interval_override: None,
            #[cfg(test)]
            capacity_override: None,
        }
    }

    pub(crate) fn runtime_status(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<RepositoryRuntimeStatus, RepositoryRuntimeError> {
        self.runtime_status_with_caller(now_unix_seconds, "history_repository.runtime_status")
    }

    pub(crate) fn runtime_status_with_caller(
        &mut self,
        now_unix_seconds: u64,
        caller_class: &'static str,
    ) -> Result<RepositoryRuntimeStatus, RepositoryRuntimeError> {
        self.sync_summary_repair_diagnostics();
        let diagnostic = self.storage.begin_diagnostic(
            HistoryStorageDiagnosticOperation::RuntimeStatus,
            caller_class,
        );
        if !self.storage_degraded {
            self.refresh_capacity_with_caller(caller_class)?;
        }
        let source_delivery = self.source_delivery_status_with_caller(
            now_unix_seconds,
            self.storage_degraded,
            self.snapshot.capacity.filesystem_available_bytes(),
            caller_class,
        )?;
        self.refresh_delivery_metrics_cache_if_due(Some(now_unix_seconds))?;
        let storage_mode = match self.storage.mode() {
            crate::state::history_storage::HistoryStorageMode::Unavailable => "unavailable",
            _ if self.storage_degraded => "sqlite_degraded",
            crate::state::history_storage::HistoryStorageMode::Sqlite => "sqlite",
            crate::state::history_storage::HistoryStorageMode::DegradedJson => "degraded_json",
        };
        let quarantined_streams = self
            .receiver
            .as_ref()
            .map(|receiver| receiver.quarantined_streams())
            .unwrap_or_default();
        let (sequence_summary_blocks_total, sequence_summary_blocks_dirty) =
            if self.uses_sqlite_history() {
                self.storage
                    .repository_history_sequence_summary_block_counts()
                    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            } else {
                (0, 0)
            };
        let retention_backlog_active = self.retention_maintenance_pending(now_unix_seconds);
        let retention_cursor_lag_seconds = self
            .snapshot
            .retention_compaction_cursor
            .as_ref()
            .map(|cursor| now_unix_seconds.saturating_sub(cursor.observed_start_unix_seconds));
        let partition_summaries_complete = self.snapshot.partition_summaries_complete;
        let status = RepositoryRuntimeStatus {
            storage_mode: storage_mode.to_owned(),
            quarantined_streams,
            capacity: self.snapshot.capacity.clone(),
            record_count: if self.uses_sqlite_history() {
                self.storage
                    .repository_history_record_count_with_caller(caller_class)
                    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            } else {
                self.snapshot.records.len()
            },
            segment_count: if self.uses_sqlite_history() {
                self.storage
                    .repository_history_segment_count_with_caller(caller_class)
                    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
            } else {
                self.snapshot.segments.len()
            },
            gap_count: self.snapshot.gaps.len(),
            sequence_summary_blocks_total,
            sequence_summary_blocks_dirty,
            sequence_summary_blocks_complete: self.snapshot.sequence_summary_blocks_complete,
            retention_backlog_active,
            retention_cursor_lag_seconds,
            partition_summaries_complete,
            history_truncated: self.snapshot.history_truncated,
            last_verified_unix_seconds: self.snapshot.last_verified_unix_seconds,
            last_anti_entropy_unix_seconds: self.snapshot.last_anti_entropy_unix_seconds,
            last_deep_verification_unix_seconds: self.snapshot.last_deep_verification_unix_seconds,
            last_dynamic_relay_attempt_unix_seconds: self
                .snapshot
                .last_dynamic_relay_attempt_unix_seconds,
            source_delivery,
            delivery_metrics: self.delivery_metrics_cache.clone(),
            summary_repairs: self.snapshot.summary_repair_diagnostics.clone(),
        };
        diagnostic.finish();
        Ok(status)
    }

    /// Build the record page index if it is missing, returning whether this call built it.
    pub(crate) fn build_repository_page_index(&mut self) -> Result<bool, RepositoryRuntimeError> {
        self.storage
            .build_repository_page_index()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    /// Build the subject coverage indexes if they are missing, returning whether this call built
    /// them. Owned by the background worker for the same reason as the page index.
    pub(crate) fn build_repository_subject_indexes(
        &mut self,
    ) -> Result<bool, RepositoryRuntimeError> {
        self.storage
            .build_repository_subject_indexes()
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }

    pub(crate) fn runtime_capacity(
        &mut self,
    ) -> Result<RepositoryCapacity, RepositoryRuntimeError> {
        if !self.storage_degraded {
            self.refresh_capacity()?;
        }
        Ok(self.snapshot.capacity.clone())
    }

    pub(crate) fn history_write_availability(&self) -> HistoryWriteAvailability {
        self.snapshot.capacity.history_write_availability()
    }

    pub(crate) fn control_plane_permitted(&self) -> bool {
        self.snapshot
            .capacity
            .history_write_availability()
            .allows_control_plane_operations()
    }

    pub(crate) fn local_history_backfill_completed(&self) -> bool {
        self.snapshot.local_history_backfill_completed
    }

    pub(crate) fn local_history_backfill_cursor(&self) -> Option<&str> {
        self.snapshot.local_history_backfill_cursor.as_deref()
    }

    pub(crate) fn repair_legacy_tombstone_metadata(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<bool, RepositoryRuntimeError> {
        if !self.tombstones.repair_epoch_zero_metadata(now_unix_seconds) {
            return Ok(false);
        }
        self.persist_control_state()?;
        Ok(true)
    }

    pub(crate) fn checkpoint_local_history_backfill(
        &mut self,
        page_cursor: Option<String>,
        completed: bool,
    ) -> Result<(), RepositoryRuntimeError> {
        self.snapshot.local_history_backfill_cursor = page_cursor;
        self.snapshot.local_history_backfill_completed = completed;
        self.persist_control_state()
    }

    pub(crate) fn mark_local_history_backfill_completed(
        &mut self,
    ) -> Result<(), RepositoryRuntimeError> {
        self.checkpoint_local_history_backfill(None, true)
    }

    pub(crate) fn initial_peer_backfill_epoch(
        &mut self,
        cluster_id: &str,
        source_node_id: &str,
        peer_node_id: &str,
    ) -> Result<u64, RepositoryRuntimeError> {
        if let Some(epoch) = self
            .snapshot
            .initial_peer_backfills
            .get(peer_node_id)
            .map(|checkpoint| checkpoint.epoch)
            .filter(|epoch| *epoch != 0)
        {
            return Ok(epoch);
        }
        let allocator_node_id = format!("{source_node_id}:initial-backfill:{peer_node_id}");
        let result = self.storage.allocate_repository_source_epoch(
            cluster_id,
            &allocator_node_id,
            crate::state::history_repository::replica::source_epoch(cluster_id, &allocator_node_id),
        );
        let epoch = self.finish_storage_write(result)?;
        self.snapshot
            .initial_peer_backfills
            .entry(peer_node_id.to_owned())
            .or_default()
            .epoch = epoch;
        self.persist_control_state()?;
        Ok(epoch)
    }

    pub(crate) fn begin_dynamic_relay_attempt(
        &mut self,
        now_unix_seconds: u64,
    ) -> Result<bool, RepositoryRuntimeError> {
        if !self.legacy_segment_cursor_index_is_complete() {
            return Ok(false);
        }
        let jitter_seconds = self
            .snapshot
            .cluster_id
            .as_deref()
            .map(|cluster_id| u64::from(Sha256::digest(cluster_id.as_bytes())[0]) % (5 * 60))
            .unwrap_or_default();
        let due = self
            .snapshot
            .last_dynamic_relay_attempt_unix_seconds
            .is_none_or(|last| now_unix_seconds.saturating_sub(last) >= 60 * 60 + jitter_seconds);
        if due {
            self.snapshot.last_dynamic_relay_attempt_unix_seconds = Some(now_unix_seconds);
            self.persist_control_state_lazy()?;
        }
        Ok(due)
    }

    #[cfg(test)]
    pub(crate) fn force_capacity_for_test(
        &mut self,
        used_bytes: u64,
        filesystem_available_bytes: u64,
    ) -> Result<(), RepositoryRuntimeError> {
        self.snapshot
            .capacity
            .record_usage(used_bytes, filesystem_available_bytes)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?;
        #[cfg(test)]
        {
            self.capacity_override = Some((used_bytes, filesystem_available_bytes));
        }
        Ok(())
    }

    fn refresh_capacity(&mut self) -> Result<(), RepositoryRuntimeError> {
        self.refresh_capacity_with_caller("history_repository.capacity")
    }

    fn refresh_capacity_with_caller(
        &mut self,
        caller_class: &'static str,
    ) -> Result<(), RepositoryRuntimeError> {
        #[cfg(test)]
        let capacity = self.capacity_override;
        #[cfg(not(test))]
        let capacity: Option<(u64, u64)> = None;
        let (used_bytes, available) = match capacity {
            Some(capacity) => capacity,
            None => (
                if self.uses_sqlite_history() {
                    self.storage
                        .repository_history_used_bytes_with_caller(caller_class)
                        .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?
                } else {
                    self.serialized_snapshot_len()?
                },
                self.storage
                    .available_bytes()
                    .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))?,
            ),
        };
        self.snapshot
            .capacity
            .record_usage(used_bytes, available)
            .map_err(|error| RepositoryRuntimeError::Storage(error.to_string()))
    }
}

mod backfill;
#[cfg(test)]
#[path = "runtime/backfill_order_tests.rs"]
mod backfill_order_tests;
mod base64_bytes;
mod capacity;
mod helpers;
mod initial_peer;
#[cfg(test)]
#[path = "runtime/legacy_cursor_tests.rs"]
mod legacy_cursor_tests;
#[cfg(test)]
#[path = "runtime/legacy_relay_tests.rs"]
mod legacy_relay_tests;
mod local_history_backfill;
mod original_source;
mod paths;
mod query;
mod receive;
mod recovery_refresh;
mod repair_batch;
mod retention;
mod scheduling;
mod sequence_summary;
pub(crate) mod source;
mod storage;
mod sync;
use helpers::{
    is_known_schema, known_schemas, serialized_response_overhead, sync_receipt,
    watermark_from_cursor,
};
pub(crate) use sync::RepositoryReplicaSummary;

pub(crate) fn source_epoch(cluster_id: &str, node_id: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"xp-history-source-epoch-v1\0");
    hasher.update(cluster_id.as_bytes());
    hasher.update([0]);
    hasher.update(node_id.as_bytes());
    hasher.update(b"stable-source-epoch");
    let bytes: [u8; 32] = hasher.finalize().into();
    (u64::from_be_bytes(bytes[..8].try_into().expect("SHA-256 prefix")) & i64::MAX as u64).max(1)
}
#[cfg(test)]
#[path = "runtime/duplicate_gap_tests.rs"]
mod duplicate_gap_tests;
#[cfg(test)]
#[path = "runtime/page_replay_tests.rs"]
mod page_replay_tests;
#[cfg(test)]
#[path = "runtime/peer_backfill_tests.rs"]
mod peer_backfill_tests;
#[cfg(test)]
#[path = "runtime/query_budget_tests.rs"]
mod query_budget_tests;
#[cfg(test)]
#[path = "runtime/query_tests.rs"]
mod query_tests;
#[cfg(test)]
#[path = "runtime/quota_tests.rs"]
mod quota_tests;
#[cfg(test)]
#[path = "runtime/repair_batch_tests.rs"]
mod repair_batch_tests;
#[cfg(test)]
#[path = "runtime/repair_selection_tests.rs"]
mod repair_selection_tests;
#[cfg(test)]
#[path = "runtime/repair_tests.rs"]
mod repair_tests;
#[cfg(test)]
#[path = "runtime/retention_backlog_tests.rs"]
mod retention_backlog_tests;
#[cfg(test)]
#[path = "runtime/retention_integrity_tests.rs"]
mod retention_integrity_tests;
#[cfg(test)]
#[path = "runtime/retention_tests.rs"]
mod retention_tests;
#[cfg(test)]
#[path = "runtime/source_stream_quarantine_backend_tests.rs"]
mod source_stream_quarantine_backend_tests;
#[cfg(test)]
#[path = "runtime/source_stream_quarantine_tests.rs"]
pub(super) mod source_stream_quarantine_tests;
#[cfg(test)]
#[path = "runtime/sqlite_order_tests.rs"]
mod sqlite_order_tests;
#[path = "runtime/sync_page.rs"]
mod sync_page;
#[cfg(test)]
#[path = "runtime/sync_page_tests.rs"]
mod sync_page_tests;
#[cfg(test)]
#[path = "runtime/sync_tests.rs"]
mod sync_tests;
#[cfg(test)]
#[path = "runtime/tests.rs"]
mod tests;
