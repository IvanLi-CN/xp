use super::*;

/// Persist collector-reported terminal stream conflicts and log each one exactly once.
pub(super) async fn record_source_stream_quarantines(
    state: &AppState,
    selected_repository_id: &str,
    quarantines: &[crate::history_sync::StreamQuarantine],
) -> anyhow::Result<()> {
    if quarantines.is_empty() {
        return Ok(());
    }
    let mut runtime = state.repository_replica.lock().await;
    repository_blocking(|| {
        for quarantine in quarantines {
            match runtime.record_local_source_stream_quarantine(quarantine) {
                Ok(true) => tracing::warn!(
                    repository = selected_repository_id,
                    stream = %quarantine.stream,
                    quarantined_epoch = quarantine.quarantined_epoch,
                    receiver_watermark = quarantine.receiver_watermark,
                    next_epoch = quarantine.next_epoch,
                    "history source stream quarantined; run xp-ops xp history-stream-reset"
                ),
                Ok(false) => {}
                // A quarantine that never reaches durable state keeps the stream capturing and
                // retrying the same chain, which is the failure this path exists to end. Surface
                // it instead of logging and continuing.
                Err(error) => return Err(error),
            }
        }
        Ok::<(), RepositoryRuntimeError>(())
    })?;
    Ok(())
}
