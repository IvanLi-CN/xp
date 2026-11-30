use super::*;

/// Report one newly applied terminal stream conflict. Callers invoke this only after the
/// quarantine reached durable state, so a crash between the two cannot produce a log line for a
/// quarantine the node does not hold.
pub(super) fn log_source_stream_quarantine(
    selected_repository_id: &str,
    quarantine: &crate::history_sync::StreamQuarantine,
) {
    tracing::warn!(
        repository = selected_repository_id,
        stream = %quarantine.stream,
        quarantined_epoch = quarantine.quarantined_epoch,
        receiver_watermark = quarantine.receiver_watermark,
        next_epoch = quarantine.next_epoch,
        "history source stream quarantined; run xp-ops xp history-stream-reset"
    );
}

/// Persist collector-reported terminal stream conflicts the delivery round did not already commit
/// alongside an acknowledgement, and log each one once it is durable.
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
                Ok(true) => log_source_stream_quarantine(selected_repository_id, quarantine),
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

/// Acknowledge one delivered page, committing any terminal stream conflicts in the same
/// transaction. A quarantine that arrives without its own acknowledgement still has to become
/// durable, so it is persisted separately afterwards.
#[allow(clippy::too_many_arguments)]
pub(super) async fn acknowledge_with_quarantines(
    state: &AppState,
    selected_repository_id: &str,
    acknowledged_segments: &[crate::state::history_repository::replica::RepositoryReplicaSegment],
    quarantined_streams: &mut Vec<crate::history_sync::StreamQuarantine>,
    now: u64,
    attempted_segments: u64,
    delivery_outcome: &'static str,
) -> anyhow::Result<()> {
    if !acknowledged_segments.is_empty() {
        let delivery_path = if selected_repository_id == state.cluster.node_id {
            "local"
        } else {
            "direct"
        };
        let mut runtime = state.repository_replica.lock().await;
        let committed = repository_blocking(|| {
            // The quarantines ride the acknowledgement transaction, so a stream turns terminal in
            // the same commit that drops the segments the collector accepted.
            runtime.acknowledge_with_stream_quarantines(
                acknowledged_segments,
                quarantined_streams,
                now,
                delivery_path,
                crate::state::history_storage::SourceDeliveryAttempt {
                    now_unix_seconds: now,
                    attempts: attempted_segments,
                    successes: u64::try_from(acknowledged_segments.len()).unwrap_or(u64::MAX),
                    outcome: delivery_outcome,
                    target_repository_id: Some(selected_repository_id.to_owned()),
                },
            )
        })?;
        if !committed.is_empty() {
            // The acknowledgement transaction carried these entries; nothing left to persist.
            for quarantine in quarantined_streams.iter() {
                if committed.contains(&quarantine.stream) {
                    log_source_stream_quarantine(selected_repository_id, quarantine);
                }
            }
            quarantined_streams.retain(|quarantine| !committed.contains(&quarantine.stream));
        }
    }
    // An empty page, or a conflict on a round that delivered nothing, still has to become durable.
    record_source_stream_quarantines(state, selected_repository_id, quarantined_streams).await;
    Ok(())
}

/// Recover from a fork the local collector rejected.
///
/// Adopting the epoch the receiver named restarts every stream at sequence 0 on the chain the
/// receiver actually holds, so capture keeps running without an operator. Only a conflict adoption
/// cannot resolve stays terminal: those are recorded as quarantines and returned, so the caller can
/// report the round as a rejection and wait for `xp-ops xp history-stream-reset`.
pub(super) async fn recover_rejected_fork(
    state: &AppState,
    selected_repository_id: &str,
    error: &anyhow::Error,
) -> Vec<crate::history_sync::StreamQuarantine> {
    let quarantine = error
        .downcast_ref::<RepositoryRuntimeError>()
        .and_then(RepositoryRuntimeError::stream_quarantine)
        .cloned();
    let Some(quarantine) = quarantine else {
        return Vec::new();
    };
    let adopted = {
        let mut runtime = state.repository_replica.lock().await;
        let next_epoch = quarantine.next_epoch();
        match repository_blocking(|| runtime.adopt_rejected_source_epoch(next_epoch)) {
            Ok(adopted) => {
                if adopted {
                    tracing::warn!(
                        repository = selected_repository_id,
                        next_epoch,
                        "history source adopted the epoch named by a fork rejection"
                    );
                }
                adopted
            }
            Err(error) => {
                tracing::warn!(
                    repository = selected_repository_id,
                    next_epoch,
                    error = %error,
                    "history source could not adopt a rejected fork epoch"
                );
                false
            }
        }
    };
    // An adopted stream is not terminal: adoption drops the superseded tail and capture restarts on
    // the accepted chain. Only what adoption could not resolve awaits an explicit reset.
    if adopted {
        return Vec::new();
    }
    let quarantines = vec![quarantine];
    record_source_stream_quarantines(state, selected_repository_id, &quarantines).await;
    quarantines
}
