use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::MissedTickBehavior;

use crate::state::history_repository::replica::RepositoryRuntimeError;

use super::super::super::AppState;

// Separate bounded maintenance from the five-minute network replication cycle. Mutation
// triggers cover late rows behind the migration cursor, so continuous writes do not rewind it.
pub(super) fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            run_maintenance_cycle(&state).await;
        }
    });
}

pub(super) async fn run_maintenance_cycle(state: &AppState) {
    // Coalesced maintenance and delivery observability progress is flushed on the same five
    // second cadence for every node, including source-only runtimes that never reach the
    // repository maintenance below. Critical state keeps persisting from its own commit path.
    let replica = state.repository_replica.clone();
    let flushed =
        tokio::task::spawn_blocking(move || replica.blocking_lock().flush_control_state_if_due())
            .await;
    if let Ok(Err(error)) = flushed {
        tracing::warn!(%error, "history control state flush deferred");
    }
    let local_is_repository = {
        let store = state.store.lock().await;
        store
            .state()
            .repository_membership
            .as_ref()
            .is_some_and(|membership| {
                membership
                    .members()
                    .iter()
                    .any(|member| member.identity().node_id().as_str() == state.cluster.node_id)
            })
    };
    if !local_is_repository {
        return;
    }

    // Retention owns its own five-second page budget. It must not be gated by historical ingest
    // or source backfill: a repository behind its retention cutoff otherwise rewrites the same
    // partition cache forever. Each page is byte-bounded and yields the replica lock between
    // pages so live delivery keeps its turn.
    let retention_started = std::time::Instant::now();
    for _ in 0..8 {
        if retention_started.elapsed() >= Duration::from_secs(2) {
            break;
        }
        let replica = state.repository_replica.clone();
        let now_unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let result =
            tokio::task::spawn_blocking(move || -> Result<bool, RepositoryRuntimeError> {
                let mut runtime = replica.blocking_lock();
                if !runtime.retention_maintenance_pending(now_unix_seconds) {
                    return Ok(false);
                }
                let before = runtime.retention_progress_token();
                runtime.prune_retention(now_unix_seconds)?;
                Ok(runtime.retention_progress_token() != before)
            })
            .await;
        match result {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => break,
            Ok(Err(error)) => {
                tracing::debug!(%error, "history retention worker deferred");
                break;
            }
            Err(error) => {
                tracing::warn!(%error, "history retention worker failed");
                break;
            }
        }
        tokio::task::yield_now().await;
    }

    // Initial source backfill is the only path that can close a historical hole. It is
    // write-heavy and uses the same replica mutex; defer derived summary rebuilds until
    // the source baseline is complete so metadata maintenance cannot starve convergence.
    if super::backfill::initial_history_source_backfill_pending(state).await {
        return;
    }
    let summary_started = std::time::Instant::now();
    for _ in 0..16 {
        if summary_started.elapsed() >= Duration::from_secs(2) {
            break;
        }
        let replica = state.repository_replica.clone();
        let result =
            tokio::task::spawn_blocking(move || -> Result<bool, RepositoryRuntimeError> {
                let mut runtime = replica.blocking_lock();
                if runtime.derived_maintenance_deferred() {
                    return Ok(true);
                }
                runtime.advance_sequence_summary_block_rebuild_slice(1)
            })
            .await;
        match result {
            Ok(Ok(true)) => break,
            Ok(Ok(false)) => {}
            Ok(Err(error)) => {
                tracing::debug!(%error, "history sequence summary deferred");
                break;
            }
            Err(error) => {
                tracing::warn!(%error, "history sequence summary worker failed");
                break;
            }
        }
        // A queued live delivery must be able to acquire the fair replica mutex before
        // another derived summary block. Never cancel a running SQLite transaction.
        tokio::task::yield_now().await;
    }
    let started = std::time::Instant::now();
    for _ in 0..8 {
        if started.elapsed() >= Duration::from_secs(2) {
            break;
        }
        let replica = state.repository_replica.clone();
        let result = tokio::task::spawn_blocking(move || {
            replica.blocking_lock().compact_repository_payload_page()
        })
        .await;
        match result {
            Ok(Ok(0)) => break,
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "history payload encoding deferred");
                break;
            }
            Err(error) => {
                tracing::warn!(%error, "history payload encoding worker failed");
                break;
            }
        }
    }
}
