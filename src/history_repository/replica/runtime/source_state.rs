use super::*;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LocalSourceState {
    #[serde(default)]
    pub(super) epoch: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) node_id: String,
    #[serde(default)]
    pub(super) streams: BTreeMap<String, LocalSourceStreamState>,
    #[serde(default)]
    pub(super) last_dynamic_relay_attempt_unix_seconds: Option<u64>,
    #[serde(default)]
    pub(super) primary_failure_cycles: u8,
    #[serde(default)]
    pub(super) standby_success_cycles: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) primary_failure_repository_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) backpressure_gaps: BTreeMap<String, LocalSourceGap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) backpressure_gap_cursor: Option<String>,
    #[serde(skip)]
    pub(super) replay_window_cursor: Option<String>,
    #[serde(skip)]
    pub(super) deletion_marker_scan_cursor: Option<String>,
    /// Runtime-only `(pending_segments, pending_bytes)` recorded when `insert_journal_rows()`
    /// rejects a write at the physical hard cap. Keeps `source_delivery_capture_paused()` true
    /// until total usage drops below this watermark or a write succeeds.
    #[serde(skip)]
    pub(super) hard_cap_rejection_watermark: Option<(usize, u64)>,
    /// Durable marker-to-cursor mapping. Tombstones use their own stream, so their sequence
    /// cannot be reconstructed from the affected schema's live cursor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) deletion_marker_keys: BTreeMap<String, ReplicaRecordKey>,
    /// Streams a collector rejected permanently. They keep their unacknowledged rows and stop
    /// capturing new records until an explicit local reset starts a new stream epoch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) quarantined_streams: BTreeMap<String, StreamQuarantine>,
}
pub(crate) struct LocalSourceQueueOptions<'a> {
    pub(super) ready_repositories: &'a [String],
    pub(super) _max_pending_segments_per_stream: usize,
    pub(super) persist: bool,
    pub(super) defer_journal: bool,
}
impl LocalSourceState {
    pub(crate) fn stream_checkpoint(&self, stream: &str) -> Option<(u64, Option<[u8; 32]>)> {
        self.streams
            .get(stream)
            .map(|state| (state.next_sequence, state.previous_segment_hash))
    }

    pub(crate) fn has_never_emitted_tombstones(&self) -> bool {
        self.streams
            .get("tombstone")
            .is_none_or(|state| state.next_sequence == 0 && state.previous_segment_hash.is_none())
            && self.deletion_marker_keys.is_empty()
            && !self.backpressure_gaps.contains_key("tombstone")
    }

    pub(crate) fn has_tombstone_backpressure_gap(&self) -> bool {
        self.backpressure_gaps.contains_key("tombstone")
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
    /// The epoch a stream emits. A quarantined stream may be reset to its own later epoch.
    pub(crate) fn stream_epoch(&self, stream: &str) -> u64 {
        self.streams
            .get(stream)
            .map(|state| state.epoch)
            .filter(|epoch| *epoch != 0)
            .unwrap_or(self.epoch)
    }
    pub(crate) fn quarantined_stream(&self, stream: &str) -> Option<&StreamQuarantine> {
        self.quarantined_streams.get(stream)
    }
    pub(crate) fn node_id(&self) -> Option<&str> {
        (!self.node_id.is_empty()).then_some(self.node_id.as_str())
    }
    pub(crate) fn clear_pending(&mut self) {
        for stream in self.streams.values_mut() {
            stream.pending.clear();
        }
    }

    pub(crate) fn pending_segment_by_id(&self, segment_id: &str) -> Option<&StoredSegment> {
        self.streams
            .values()
            .flat_map(|stream| stream.pending.iter())
            .find(|segment| segment.id == segment_id)
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LocalSourceStreamState {
    /// Explicit stream epoch. Zero keeps following the node-wide source epoch.
    #[serde(default)]
    pub(super) epoch: u64,
    #[serde(default)]
    pub(super) next_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) previous_segment_hash: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(super) pending: VecDeque<StoredSegment>,
    #[serde(default)]
    pub(super) backpressured_records: u64,
}
impl LocalSourceStreamState {
    pub(crate) fn epoch_or(&self, node_epoch: u64) -> u64 {
        if self.epoch == 0 {
            node_epoch
        } else {
            self.epoch
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LocalSourceGap {
    pub(super) source_epoch: u64,
    pub(super) first_sequence: u64,
    pub(super) last_sequence: u64,
    pub(super) start_unix_seconds: u64,
    pub(super) end_unix_seconds: u64,
}
