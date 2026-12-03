use serde::Deserialize;

use crate::state::history_repository::identity::RepositoryNodeId;
use crate::state::history_repository::replica::RepositoryReplicaSummary;

/// Predecessor v3 clients treat a summary with more than 1024 blocks as unpublished. Keep that
/// wire behavior unless the caller explicitly opts into the larger page with `sequence_blocks=all`.
pub(super) const LEGACY_MAX_SEQUENCE_SUMMARY_BLOCKS: usize = 1024;

#[derive(Debug, Deserialize)]
pub(crate) struct RepositorySummaryQuery {
    #[serde(default)]
    pub(super) after_segment_id: Option<String>,
    #[serde(default)]
    pub(super) source_node_id: Option<RepositoryNodeId>,
    #[serde(default)]
    pub(super) deep_verification: bool,
    pub(super) summary_version: Option<u8>,
    #[serde(default)]
    pub(super) source_summary_revision: Option<String>,
    /// `all` opts into the larger v3 block page; absent keeps predecessor wire behavior.
    #[serde(default)]
    pub(super) sequence_blocks: Option<String>,
}

/// Keep predecessor v3 clients on their previous v1 fallback when a larger block page would be
/// unusable to them. New clients opt in through `sequence_blocks=all`.
pub(super) fn apply_legacy_block_limit(summary: &mut RepositoryReplicaSummary, allow_all: bool) {
    if allow_all || summary.sequence_blocks.len() <= LEGACY_MAX_SEQUENCE_SUMMARY_BLOCKS {
        return;
    }
    summary.sequence_blocks.clear();
    summary.summary_version = 1;
    summary.partitions_included &= !summary.partitions.is_empty();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::history_repository::replica::RepositorySequenceBlockSummary;

    fn block(index: u64) -> RepositorySequenceBlockSummary {
        RepositorySequenceBlockSummary {
            source_node_id: "source".to_owned(),
            source_epoch: 1,
            stream: "runtime".to_owned(),
            block_index: index,
            first_sequence: index * 4096,
            last_sequence: index * 4096,
            hash: [0; 32],
            record_count: 1,
        }
    }

    fn summary(blocks: u64) -> RepositoryReplicaSummary {
        RepositoryReplicaSummary {
            segment_ids: Vec::new(),
            next_segment_id: None,
            source_summary_revision: None,
            partitions: Vec::new(),
            summary_version: 3,
            sequence_blocks: (0..blocks).map(block).collect(),
            partitions_included: true,
            gaps: Vec::new(),
            last_verified_unix_seconds: None,
            history_truncated: false,
        }
    }

    #[test]
    fn legacy_clients_keep_the_predecessor_block_cap() {
        let mut legacy = summary(1025);
        apply_legacy_block_limit(&mut legacy, false);
        assert!(legacy.sequence_blocks.is_empty());
        assert_eq!(legacy.summary_version, 1);
        assert!(!legacy.partitions_included);

        let mut at_limit = summary(1024);
        apply_legacy_block_limit(&mut at_limit, false);
        assert_eq!(at_limit.sequence_blocks.len(), 1024);

        let mut opted_in = summary(1025);
        apply_legacy_block_limit(&mut opted_in, true);
        assert_eq!(opted_in.sequence_blocks.len(), 1025);
        assert_eq!(opted_in.summary_version, 3);
    }
}
