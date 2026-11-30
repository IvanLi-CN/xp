use super::*;

/// Persist collector-reported terminal stream conflicts and log each one exactly once.
pub(super) async fn record_source_stream_quarantines(
    state: &AppState,
    selected_repository_id: &str,
    quarantines: &[crate::history_sync::StreamQuarantine],
) -> () {
    if quarantines.is_empty() {
        return;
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
                // retrying the same chain, which is the failure this path exists to end. Report it
                // loudly, but do not abort the round: every stream that already delivered must
                // still be acknowledged, or the next cycle replays work that already succeeded.
                Err(error) => tracing::error!(
                    repository = selected_repository_id,
                    stream = %quarantine.stream,
                    error = %error,
                    "failed to persist local history source stream quarantine"
                ),
            }
        }
    });
}
