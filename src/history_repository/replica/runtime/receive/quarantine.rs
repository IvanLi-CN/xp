use super::*;

impl RepositoryReplicaRuntime {
    /// Persist a terminal per-stream quarantine even when the failing receive attempt was rolled
    /// back. The quarantine is receiver state, not a partial record commit, so a restart must keep
    /// rejecting the same stream until the source starts a new epoch.
    pub(super) fn persist_stream_quarantine(
        &mut self,
        quarantine: &crate::history_sync::StreamQuarantine,
    ) -> Result<(), RepositoryRuntimeError> {
        self.ensure_receiver()?;
        let receiver = self.receiver.as_mut().expect("receiver initialized");
        receiver.restore_quarantine(quarantine);
        self.snapshot.receiver = Some(receiver.checkpoint()?);
        self.persist_control_state()
    }

    /// Record the terminal state of a failed receive attempt, or the gap evidence when the failure
    /// is not a fork. Batch callers own control-state persistence, so `owned` gates the write: this
    /// path restored the receiver to the segment before, while the snapshot is the batch start, and
    /// writing here would publish a watermark covering records still held in the uncommitted
    /// mutation.
    pub(super) fn persist_failure_evidence(
        &mut self,
        quarantine: Option<&crate::history_sync::StreamQuarantine>,
        owned: bool,
    ) -> Result<(), RepositoryRuntimeError> {
        if !owned {
            return Ok(());
        }
        match quarantine {
            Some(quarantine) => self.persist_stream_quarantine(quarantine),
            None => self.persist_control_state(),
        }
    }
}
