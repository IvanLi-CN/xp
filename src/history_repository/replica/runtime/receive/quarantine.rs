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
}
