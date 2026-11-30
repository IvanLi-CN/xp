use serde::{Deserialize, Serialize};

use super::{Cursor, StreamProgress};

/// A terminal per-stream conflict. The sender must start this stream at `next_epoch` before any
/// further record can be accepted; the receiver keeps its last continuous watermark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StreamQuarantine {
    pub(crate) source_node_id: String,
    pub(crate) stream: String,
    pub(crate) quarantined_epoch: u64,
    pub(crate) receiver_watermark: u64,
    pub(crate) next_epoch: u64,
}

impl StreamQuarantine {
    pub(crate) fn stream_key(&self) -> (&str, &str) {
        (&self.source_node_id, &self.stream)
    }
    pub(crate) fn next_epoch(&self) -> u64 {
        self.next_epoch
    }
    pub(super) fn from_progress(
        first: &Cursor,
        progress: &StreamProgress,
        next_epoch: u64,
    ) -> Self {
        Self {
            source_node_id: first.source_node_id.clone(),
            stream: first.stream.clone(),
            quarantined_epoch: progress.epoch,
            receiver_watermark: progress.last_sequence,
            next_epoch,
        }
    }
}
