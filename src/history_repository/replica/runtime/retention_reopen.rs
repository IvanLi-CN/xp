use super::RepositoryReplicaRuntime;

impl RepositoryReplicaRuntime {
    pub(super) fn reopen_retention_compaction_for_late_record(
        &mut self,
        segment: &crate::history_sync::CanonicalSegment,
        now_unix_seconds: u64,
    ) {
        let historical =
            segment.opened_at_unix_seconds().saturating_add(15 * 60) < now_unix_seconds;
        if historical {
            // Historical data can arrive inside a bucket that retention already compacted.
            // Re-run a bounded sweep instead of assuming the forward cursor covers it.
            self.mark_retention_late_dirty();
            return;
        }
        let Some(cursor) = self.snapshot.retention_compaction_cursor.as_ref() else {
            return;
        };
        let first = segment.first_cursor();
        let incoming = (
            segment.opened_at_unix_seconds(),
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
        if incoming <= completed {
            // A forward keyset pass must keep its progress. Record a bounded follow-up sweep
            // instead of restarting the whole retained window on every historical segment.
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
