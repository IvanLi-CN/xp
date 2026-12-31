use super::super::RepositoryRetentionPolicy;
use super::RepositoryReplicaRuntime;

impl RepositoryReplicaRuntime {
    pub(super) fn reopen_retention_compaction_for_late_record(
        &mut self,
        segment: &crate::history_sync::CanonicalSegment,
        now_unix_seconds: u64,
    ) {
        // Records younger than the retention cutoff keep minute detail and are never rewritten
        // by a sweep, so a delayed but still-retained segment cannot re-enter a compacted
        // bucket. Only a segment below the cutoff can arrive behind the compacted range.
        let cutoff = now_unix_seconds
            .saturating_sub(RepositoryRetentionPolicy::default().minute_retention_seconds());
        if segment.closed_at_unix_seconds() < cutoff {
            // Historical data can arrive inside a bucket that retention already compacted.
            // Record a bounded follow-up sweep instead of assuming the forward cursor covers it.
            self.mark_retention_late_dirty();
            return;
        }
        let Some(cursor) = self.snapshot.retention_compaction_cursor.as_ref() else {
            return;
        };
        let first = segment.first_cursor();
        let incoming = (
            segment.closed_at_unix_seconds(),
            first.source_node_id(),
            first.source_epoch(),
            first.stream(),
            first.sequence(),
        );
        let completed = (
            cursor.observed_start_unix_seconds,
            cursor.source_node_id.as_str(),
            cursor.source_epoch,
            cursor.stream.as_str(),
            cursor.sequence,
        );
        // The persisted cursor normally stays below the cutoff, so a segment at or above the
        // cutoff only lands at or behind it after a clock rollback. Mark it late as well: its
        // bucket may already be compacted and the next pass restarts to re-merge it.
        if incoming <= completed {
            self.mark_retention_late_dirty();
        }
    }

    fn mark_retention_late_dirty(&mut self) {
        self.snapshot.retention.late_dirty = true;
        self.snapshot.retention.late_generation =
            self.snapshot.retention.late_generation.wrapping_add(1);
        self.retention_backlog_active = true;
    }
}
