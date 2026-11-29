mod quarantine;
use quarantine::record_source_stream_quarantines;
mod repair_progress;
use repair_progress::remove_delivered_repair_segment_ids;
mod acknowledgements;
use super::super::AppState;
use super::{RepositoryRepairRequest, RepositoryTombstoneAcknowledgementRequest};
use crate::{
    control_plane_mesh::MeshPeerTarget,
    history_sync::{CanonicalSegment, Cursor, RelayKeypair, SignedSegment, SyncRecord},
    state::history_repository::{
        control::{
            RepositoryLifecycle, RepositoryMemberRuntimePatch, RepositoryMemberRuntimeUpdate,
        },
        identity::RepositoryNodeId,
        replica::{
            ReplicaWork, RepositoryRepairBatch, RepositoryReplicaSummary, RepositoryRuntimeError,
            RepositoryTombstoneAcknowledgement, rendezvous_collectors,
        },
    },
    state::history_storage::SourceDeliveryAttempt,
};
#[cfg(test)]
use acknowledgements::missing_tombstone_ack_peer;
use acknowledgements::propagate_tombstone_acknowledgements;
mod relay_identity;
use axum::http::Method;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
pub(super) use relay_identity::cluster_relay_keypair;
#[cfg(test)]
use relay_identity::relay_keypair_from_cluster_material;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
const REPOSITORY_REPLICATION_INTERVAL: Duration = Duration::from_secs(5);
const SOURCE_COLLECTION_INTERVAL: Duration = Duration::from_secs(5);
const REPOSITORY_REQUEST_BUDGET: Duration = Duration::from_secs(60);
// One initial-source page may scan a large source snapshot, consume the direct request budget,
// and still need to commit its receiver/checkpoint transaction on a multi-gigabyte SQLite store.
// Keep the lifecycle worker alive long enough to finish that bounded unit while retaining a
// finite escape hatch for a stuck storage operation.
const REPOSITORY_MAINTENANCE_BUDGET: Duration = Duration::from_secs(300);
const MAX_REPOSITORY_PEERS_PER_CYCLE: usize = 4;
const READY_STABILITY_WINDOW: Duration = Duration::from_secs(5 * 60);
const CLUSTER_RELAY_KEY_CONTEXT: &[u8] = b"xp-history-repository-relay-key-v1\0";
mod backfill;
mod blocking;
mod capacity_sync;
use capacity_sync::sync_local_repository_capacity;
mod convergence;
mod deep_repair;
mod direct;
mod legacy_segment_index;
mod page_index;
mod ready_peers;
mod repair;
mod sequence_summary;
mod source;
mod source_delivery;
mod source_records;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use backfill::{
    HistoricalBackfillCollector, HistoricalBackfillSortKey, catch_up_before_pending_local,
    peer_backfill_stream_for_record, peer_backfill_stream_for_schema, should_restart_peer_backfill,
    should_run_initial_catch_up, source_stream_for_schema,
};
pub(super) use backfill::{RepositoryInitialBackfillPage, initial_backfill_page_stable};
use backfill::{advance_initial_catch_up, pull_peer_initial_history};
pub(super) use blocking::repository_blocking;
use blocking::repository_op;
use convergence::update_local_replica_convergence;
#[cfg(test)]
use deep_repair::deep_repair_requires_tiered_backfill;
use deep_repair::restart_tiered_backfill_after_incomplete_deep_repair;
use direct::clear_peer_deep_verification;
pub(super) use direct::{
    RepositoryDirectError, preserve_history_truncated, repository_direct_request,
    repository_direct_request_body, repository_read_only_direct_request,
};
pub(super) use ready_peers::{
    available_ready_repository_ids, ready_repository_peers, ready_repository_peers_for_catch_up,
    ready_repository_peers_with_metadata_status,
};
use repair::remove_unavailable_repair_segment_ids;
#[cfg(test)]
pub(super) use source::should_fanout_tombstone_acknowledgements;
use source::{
    receive_local_source_segments, repair_legacy_tombstone_metadata, source_record,
    source_record_with_key, source_record_with_key_for_subject,
};
#[cfg(test)]
use source_records::source_records_with_deletions;
use source_records::{SourceRecordBatch, source_records};
pub(crate) fn spawn_repository_replica_worker(state: AppState) {
    legacy_segment_index::spawn(state.clone());
    page_index::spawn(state.clone());
    sequence_summary::spawn(state.clone());
    source::spawn_local_source_worker(state.clone());
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(REPOSITORY_REPLICATION_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(error) = replicate_ready_repositories(&state).await {
                tracing::debug!(error = %error, "history repository replication cycle skipped");
            }
        }
    });
}
async fn replicate_ready_repositories(state: &AppState) -> anyhow::Result<()> {
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or_default();
    let Ok((ready_repository_ids, peers, missing_metadata)) =
        ready_repository_peers_with_metadata_status(state).await
    else {
        return Ok(());
    };
    let available_ready_repository_ids =
        available_ready_repository_ids(&ready_repository_ids, &peers);
    let known_source_node_ids = known_history_source_node_ids(state).await;
    let active_peer_node_ids = known_source_node_ids
        .iter()
        .filter(|node_id| *node_id != &state.cluster.node_id)
        .cloned()
        .collect::<BTreeSet<_>>();
    let pruned_stale_checkpoints = repository_op(&state.repository_replica, |runtime| {
        runtime.prune_initial_peer_backfill_checkpoints(&active_peer_node_ids)
    })
    .await?;
    if pruned_stale_checkpoints > 0 {
        tracing::info!(
            count = pruned_stale_checkpoints,
            "removed initial history backfill checkpoints for inactive peers"
        );
    }
    if !ready_repository_ids
        .iter()
        .any(|id| id == &state.cluster.node_id)
    {
        return Ok(());
    }
    let normalized_local_gaps = repository_op(&state.repository_replica, |runtime| {
        runtime.normalize_unproven_local_source_gaps()
    })
    .await?;
    if normalized_local_gaps > 0 {
        tracing::info!(
            count = normalized_local_gaps,
            "downgraded unproven local history gaps to recoverable"
        );
    }
    let source_backfill_pending = backfill::initial_history_source_backfill_pending(state).await;
    if source_backfill_pending {
        // Initial source import is the only path that can close a historical hole. Do not let
        // retention, summary rebuild, or anti-entropy maintenance take the same runtime mutex
        // while those bounded source pages are being committed. The next replication tick
        // resumes all maintenance after the current registered sources are complete.
        return Ok(());
    }
    let mut runtime = state.repository_replica.lock().await;
    repository_blocking(|| runtime.prepare_for_replication(now))?;
    drop(runtime);
    let (work, tombstone_acknowledgements) = {
        let mut runtime = state.repository_replica.lock().await;
        repository_blocking(|| {
            // Keep every Raft Ready member in the tombstone ledger. Missing node metadata
            // must not turn an unacknowledged stale member into an acknowledged one.
            runtime.reconcile_ready_repositories(&ready_repository_ids)?;
            runtime.record_stale_collection_cycles(
                now,
                &available_ready_repository_ids,
                &state.cluster.node_id,
                &known_source_node_ids,
            )?;
            Ok::<_, RepositoryRuntimeError>((
                runtime.replication_work(now),
                runtime.tombstone_acknowledgement_page(&state.cluster.node_id)?,
            ))
        })?
    };
    if !tombstone_acknowledgements.acknowledgements().is_empty() {
        match propagate_tombstone_acknowledgements(
            state,
            &peers,
            &ready_repository_ids,
            tombstone_acknowledgements.acknowledgements().to_vec(),
        )
        .await
        {
            Ok(()) => {
                repository_op(&state.repository_replica, |runtime| {
                    runtime.record_tombstone_acknowledgement_delivery(
                        tombstone_acknowledgements.next_cursor(),
                    )
                })
                .await?;
            }
            Err(error) => tracing::debug!(
                error = %error,
                "history repository tombstone acknowledgement retry failed"
            ),
        }
    }
    if !work.is_anti_entropy() {
        return Ok(());
    }
    let selected_peer_ids = repository_op(&state.repository_replica, |runtime| {
        runtime.next_replication_peers(
            &ready_repository_ids,
            &state.cluster.node_id,
            MAX_REPOSITORY_PEERS_PER_CYCLE,
        )
    })
    .await?;
    let peers_to_replicate = selected_peer_ids
        .iter()
        .filter_map(|repository_id| peers.iter().find(|peer| peer.node_id == *repository_id))
        .collect::<Vec<_>>();
    let mut synchronized = false;
    let mut deep_verification_succeeded =
        if work.is_deep_verification() && selected_peer_ids.is_empty() {
            let runtime = state.repository_replica.lock().await;
            runtime.partition_summaries_ready() || runtime.sequence_summary_blocks_ready()
        } else {
            false
        };
    for peer in peers_to_replicate {
        match replicate_peer(state, peer, &ready_repository_ids, &peers, now, work, true).await {
            Ok(directly_converged) => {
                synchronized = true;
                if work.is_deep_verification() && directly_converged {
                    deep_verification_succeeded =
                        repository_op(&state.repository_replica, |runtime| {
                            runtime.record_direct_peer_deep_verification(
                                &peer.node_id,
                                &ready_repository_ids,
                                &state.cluster.node_id,
                                work,
                            )
                        })
                        .await?;
                } else if work.is_deep_verification() {
                    clear_peer_deep_verification(state, &peer.node_id).await?;
                    deep_verification_succeeded = false;
                }
            }
            Err(error) => {
                if work.is_deep_verification() {
                    clear_peer_deep_verification(state, &peer.node_id).await?;
                    deep_verification_succeeded = false;
                }
                tracing::debug!(
                    peer = %peer.node_id,
                    error = %error,
                    "history repository peer replication failed"
                );
                // A public transport failure leaves the durable checkpoint for the next
                // retry. History synchronization must never fall back to Mesh.
            }
        }
    }
    if should_record_anti_entropy_completion(synchronized, peers.len(), missing_metadata) {
        let completed_work = completed_replication_work(work, deep_verification_succeeded);
        repository_op(&state.repository_replica, |runtime| {
            runtime.record_replication_completed(now, completed_work)
        })
        .await?;
    }
    if work.is_deep_verification() {
        update_local_replica_convergence(state, deep_verification_succeeded).await?;
    }
    Ok(())
}

fn should_record_anti_entropy_completion(
    synchronized: bool,
    peer_count: usize,
    missing_ready_metadata: bool,
) -> bool {
    !missing_ready_metadata && (synchronized || peer_count == 1)
}
async fn publish_local_history_segment(
    state: &AppState,
    ready_repository_ids: &[String],
    collector_repository_ids: Option<&[String]>,
    peers: &[MeshPeerTarget],
    now: u64,
    capture_live: bool,
) -> anyhow::Result<bool> {
    const MAX_SEGMENTS_PER_DELIVERY_PAGE: usize = 256;
    let node_id = RepositoryNodeId::try_from(state.cluster.node_id.clone())?;
    let identity = super::derived_repository_identity(state, node_id)
        .map_err(|_| anyhow::anyhow!("derive local history source identity"))?;
    let signing_key = super::derived_repository_signing_key(state, identity.node_id().as_str())
        .map_err(|_| anyhow::anyhow!("derive local history source signing key"))?;
    let (primary_repository_id, selected_repository_id) = if let Some(collector_repository_ids) =
        collector_repository_ids
    {
        let assignment = rendezvous_collectors(&state.cluster.node_id, collector_repository_ids)?;
        let primary_repository_id = assignment.primary().to_owned();
        let selected_repository_id = state
            .repository_replica
            .lock()
            .await
            .local_source_collector(&primary_repository_id, assignment.standby());
        let selected_repository_id = source_delivery::avoid_local_source_fallback(
            selected_repository_id,
            &primary_repository_id,
            &state.cluster.node_id,
            ready_repository_ids
                .iter()
                .any(|id| id == &state.cluster.node_id),
        );
        (primary_repository_id, selected_repository_id)
    } else {
        // A Ready local repository can drain its own durable outbox even when every remote
        // collector lacks usable metadata. Keep the page lossless and retry remote delivery later.
        (state.cluster.node_id.clone(), state.cluster.node_id.clone())
    };
    let mut capture_paused = !capture_live
        || repository_op(&state.repository_replica, |runtime| {
            runtime.source_delivery_capture_paused()
        })
        .await?;
    let mut source_batch = if capture_paused {
        SourceRecordBatch::empty()
    } else {
        let quarantined = repository_op(&state.repository_replica, |runtime| {
            runtime.local_source_quarantined_streams()
        })
        .await;
        source_records(state, now, &quarantined).await?
    };
    let (segments, gaps) = {
        let mut runtime = state.repository_replica.lock().await;
        repository_blocking(|| -> Result<_, RepositoryRuntimeError> {
            if let Some(version) = source_batch.deletion_snapshot_version {
                runtime.reconcile_local_source_tombstones(
                    &state.cluster.node_id,
                    &source_batch.deletion_markers,
                    version,
                )?;
            }
            let segments = if capture_paused {
                // Load a page only when the in-memory replay window is empty.
                let mut page = runtime.local_source_pending_segments_page_with_budget(
                    MAX_SEGMENTS_PER_DELIVERY_PAGE,
                    1024 * 1024,
                );
                if page.is_empty() {
                    runtime.hydrate_source_delivery_journal_with_budget(
                        MAX_SEGMENTS_PER_DELIVERY_PAGE,
                        1024 * 1024,
                    )?;
                    page = runtime.local_source_pending_segments_page_with_budget(
                        MAX_SEGMENTS_PER_DELIVERY_PAGE,
                        1024 * 1024,
                    );
                }
                page
            } else {
                // Capacity can be reached after the initial guard check (for example while another
                // source cycle commits). Treat that race exactly like a paused capture: keep the
                // generated observations pending and replay the durable page instead.
                let queue_result = if !source_batch.has_records() {
                    let mut page = runtime.local_source_pending_segments_page_with_budget(
                        MAX_SEGMENTS_PER_DELIVERY_PAGE,
                        1024 * 1024,
                    );
                    if page.is_empty() {
                        runtime.hydrate_source_delivery_journal_with_budget(
                            MAX_SEGMENTS_PER_DELIVERY_PAGE,
                            1024 * 1024,
                        )?;
                        page = runtime.local_source_pending_segments_page_with_budget(
                            MAX_SEGMENTS_PER_DELIVERY_PAGE,
                            1024 * 1024,
                        );
                    }
                    Ok(page)
                } else {
                    runtime.queue_local_source_segments_for_repositories(
                        &state.cluster.cluster_id,
                        identity.clone(),
                        &signing_key,
                        source_batch.take_records(),
                        now,
                        // The outbox must retain ACK requirements for every Ready member. The
                        // collector-only selection must not weaken tombstone
                        // bookkeeping when a Ready member has no usable metadata.
                        ready_repository_ids,
                    )
                };
                match queue_result {
                    Ok(segments) => {
                        // Journal commit makes resource rows safe to mark enqueued before collector
                        // ACK.
                        source_batch.mark_resources_enqueued(state);
                        // The queue API may return its legacy default page size. Re-read
                        // through the bounded projection for the same live/replay memory limit.
                        if segments.len() > MAX_SEGMENTS_PER_DELIVERY_PAGE {
                            runtime.local_source_pending_segments_page_with_budget(
                                MAX_SEGMENTS_PER_DELIVERY_PAGE,
                                1024 * 1024,
                            )
                        } else {
                            segments
                        }
                    }
                    Err(RepositoryRuntimeError::Storage(error))
                        if error.contains("source delivery journal capacity guard") =>
                    {
                        capture_paused = true;
                        // Re-enter through the empty-record path so the capacity preflight is
                        // bypassed while the durable journal page is still replayed.
                        let mut page = runtime.local_source_pending_segments_page_with_budget(
                            MAX_SEGMENTS_PER_DELIVERY_PAGE,
                            1024 * 1024,
                        );
                        if page.is_empty() {
                            runtime.hydrate_source_delivery_journal_with_budget(
                                MAX_SEGMENTS_PER_DELIVERY_PAGE,
                                1024 * 1024,
                            )?;
                            page = runtime.local_source_pending_segments_page_with_budget(
                                MAX_SEGMENTS_PER_DELIVERY_PAGE,
                                1024 * 1024,
                            );
                        }
                        page
                    }
                    Err(error) => return Err(error),
                }
            };
            let gaps = source_delivery::source_gap_page(
                &mut runtime,
                &state.cluster.node_id,
                &selected_repository_id,
                &segments,
                now,
            )?;
            // SQLite owns the pending wires durably. Release the duplicate window for both
            // live capture and replay before receiver rollback checkpoints clone source state.
            // JSON fallback retains its only copy; real ACKs still remove SQLite journal rows.
            runtime.clear_local_source_pending_window();
            Ok((segments, gaps))
        })?
    };
    if !capture_paused {
        source_batch
            .mark_uptime_observations_enqueued(state)
            .await?;
    }
    if segments.is_empty() && gaps.is_empty() {
        return Ok(false);
    }
    if collector_repository_ids.is_none()
        && !ready_repository_ids
            .iter()
            .any(|id| id == &state.cluster.node_id)
    {
        tracing::debug!("history source capture queued while no Ready collector is available");
        return Ok(false);
    }
    let selected_peer = peers
        .iter()
        .find(|peer| peer.node_id == selected_repository_id);
    if selected_repository_id != state.cluster.node_id && selected_peer.is_none() {
        let attempted_segments = u64::try_from(segments.len().max(gaps.len())).unwrap_or(u64::MAX);
        repository_op(&state.repository_replica, |runtime| {
            runtime.record_local_source_delivery_attempt(SourceDeliveryAttempt {
                now_unix_seconds: now,
                attempts: attempted_segments,
                successes: 0,
                outcome: "explicit_unavailable",
                target_repository_id: Some(selected_repository_id.clone()),
            })?;
            runtime.record_local_source_collector_delivery(
                &primary_repository_id,
                &selected_repository_id,
                false,
            )
        })
        .await?;
        tracing::debug!(
            repository = selected_repository_id,
            "selected history repository is unreachable"
        );
        return Ok(false);
    }
    let mut delivery_succeeded = true;
    let attempted_segments;
    let mut delivery_outcome = "success";
    let mut tombstone_acknowledgements = Vec::new();
    let mut delivered_segments = Vec::new();
    let mut delivered_local_segments = false;
    let mut quarantined_streams = Vec::new();
    if segments.is_empty() {
        delivery_succeeded = if let Some(selected_peer) = selected_peer {
            super::gaps::deliver_source_gaps(state, selected_peer, identity.clone(), gaps.clone())
                .await?
                .0
        } else {
            true
        };
    }
    if selected_repository_id == state.cluster.node_id {
        attempted_segments = u64::try_from(segments.len()).unwrap_or(u64::MAX);
        match receive_local_source_segments(state, &segments, &gaps, ready_repository_ids, now)
            .await
        {
            Ok(receipts) => {
                for receipt in receipts {
                    tombstone_acknowledgements
                        .extend(receipt.tombstone_acknowledgements().iter().cloned());
                }
                // The source page is the ACK view; remote delivery owns its partial-success list.
                delivered_local_segments = true;
            }
            Err(error) => {
                delivery_succeeded = false;
                delivery_outcome = "storage_error";
                // A rejected fork names the epoch the receiver will accept next. Adopting it
                // restarts every stream at sequence 0 on the chain the receiver actually holds, so
                // capture keeps running without an operator; this is the recovery the local
                // delivery path already relies on. Only when adoption cannot apply does the
                // conflict stay terminal and wait for `xp-ops xp history-stream-reset`.
                let rejected_epoch = match error.downcast_ref::<RepositoryRuntimeError>() {
                    Some(RepositoryRuntimeError::Protocol(
                        crate::history_sync::ProtocolError::ForkDetected { quarantine },
                    )) => Some(quarantine.next_epoch()),
                    _ => None,
                };
                let adopted = match rejected_epoch {
                    Some(next_epoch) => {
                        let mut runtime = state.repository_replica.lock().await;
                        match repository_blocking(|| {
                            runtime.adopt_rejected_source_epoch(next_epoch)
                        }) {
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
                                    "history source could not adopt the epoch named by a fork rejection"
                                );
                                false
                            }
                        }
                    }
                    None => false,
                };
                // An adopted stream is not terminal: adoption drops the superseded tail and capture
                // restarts on the accepted chain. Only the conflicts adoption cannot resolve are
                // recorded as quarantines awaiting an explicit reset.
                let local_quarantines = if adopted {
                    Vec::new()
                } else {
                    error
                        .downcast_ref::<RepositoryRuntimeError>()
                        .and_then(RepositoryRuntimeError::stream_quarantine)
                        .cloned()
                        .into_iter()
                        .collect::<Vec<_>>()
                };
                record_source_stream_quarantines(
                    state,
                    &selected_repository_id,
                    &local_quarantines,
                )
                .await;
                if !local_quarantines.is_empty() {
                    delivery_outcome = "response_error";
                }
                if let Some(RepositoryRuntimeError::Protocol(
                    crate::history_sync::ProtocolError::SequenceGap { expected, actual },
                )) = error.downcast_ref::<RepositoryRuntimeError>()
                    && actual > expected
                    && let Some(segment) = segments.iter().find(|segment| {
                        SignedSegment::from_wire(&segment.wire).is_ok_and(|signed| {
                            signed.canonical().first_cursor().sequence() == *actual
                        })
                    })
                    && let Ok(signed) = SignedSegment::from_wire(&segment.wire)
                {
                    let cursor = signed.canonical().first_cursor();
                    let mut runtime = state.repository_replica.lock().await;
                    if let Err(gap_error) = repository_blocking(|| {
                        runtime.record_local_source_delivery_gap(
                            cursor.source_epoch(),
                            cursor.stream(),
                            *expected,
                            actual.saturating_sub(1),
                            now,
                        )
                    }) {
                        tracing::warn!(
                            error = %gap_error,
                            stream = cursor.stream(),
                            expected,
                            actual,
                            "failed to persist local history source sequence gap"
                        );
                    }
                }
                if delivery_outcome == "storage_error" {
                    tracing::warn!(
                        repository = selected_repository_id,
                        error = %error,
                        "local history source segments remain queued for retry"
                    );
                }
            }
        }
    } else {
        let peer = selected_peer.expect("remote source delivery requires a peer");
        let remote_delivery = source_delivery::deliver_remote_source_segments(
            state,
            peer,
            &selected_repository_id,
            &segments,
            &gaps,
        )
        .await?;
        attempted_segments = remote_delivery.attempted_segments;
        delivery_succeeded = remote_delivery.delivery_succeeded;
        delivery_outcome = remote_delivery.delivery_outcome;
        delivered_segments = remote_delivery.delivered_segments;
        tombstone_acknowledgements = remote_delivery.tombstone_acknowledgements;
        quarantined_streams = remote_delivery.quarantined_streams;
    }
    record_source_stream_quarantines(state, &selected_repository_id, &quarantined_streams).await?;
    let acknowledged_segments = if delivered_local_segments {
        segments.as_slice()
    } else {
        delivered_segments.as_slice()
    };
    if !acknowledged_segments.is_empty() {
        let delivery_path = if selected_repository_id == state.cluster.node_id {
            "local"
        } else {
            "direct"
        };
        let mut runtime = state.repository_replica.lock().await;
        repository_blocking(|| {
            runtime.acknowledge_local_source_segments_via_without_hydrating_with_metrics(
                acknowledged_segments,
                now,
                delivery_path,
                SourceDeliveryAttempt {
                    now_unix_seconds: now,
                    attempts: attempted_segments,
                    successes: u64::try_from(acknowledged_segments.len()).unwrap_or(u64::MAX),
                    outcome: delivery_outcome,
                    target_repository_id: Some(selected_repository_id.clone()),
                },
            )
        })?;
    }
    if acknowledged_segments.is_empty() && attempted_segments > 0 {
        let mut runtime = state.repository_replica.lock().await;
        repository_blocking(|| {
            runtime.record_local_source_delivery_attempt(SourceDeliveryAttempt {
                now_unix_seconds: now,
                attempts: attempted_segments,
                successes: 0,
                outcome: delivery_outcome,
                target_repository_id: Some(selected_repository_id.clone()),
            })
        })?;
    }
    if (segments.is_empty() && delivery_succeeded && !gaps.is_empty())
        || !acknowledged_segments.is_empty()
    {
        let mut runtime = state.repository_replica.lock().await;
        repository_blocking(|| runtime.commit_local_source_gap_page(&gaps))?;
    }
    if !tombstone_acknowledgements.is_empty() {
        let mut runtime = state.repository_replica.lock().await;
        repository_blocking(|| runtime.acknowledge_tombstones(&tombstone_acknowledgements))?;
    }
    let acknowledgements_replicated = true;
    let mut runtime = state.repository_replica.lock().await;
    repository_blocking(|| {
        runtime.record_local_source_collector_delivery(
            &primary_repository_id,
            &selected_repository_id,
            delivery_succeeded,
        )
    })?;
    let tombstones_fully_acknowledged = repository_blocking(|| {
        runtime.local_source_tombstones_fully_acknowledged(
            &state.cluster.node_id,
            &source_batch.deletion_markers,
        )
    })?;
    drop(runtime);
    if delivery_succeeded && acknowledgements_replicated && tombstones_fully_acknowledged {
        source_delivery::complete_acked_source_deletions(state, &source_batch.deletion_markers)
            .await?;
    }
    Ok(delivery_succeeded)
}

async fn advance_local_repository_lifecycle(state: &AppState, now: u64) -> anyhow::Result<()> {
    repair_legacy_tombstone_metadata(state, now).await?;
    let node_id = RepositoryNodeId::try_from(state.cluster.node_id.clone())?;
    let (lifecycle, catch_up_completed, ready_repository_ids) = {
        let store = state.store.lock().await;
        let Some(membership) = store.state().repository_membership.as_ref() else {
            return Ok(());
        };
        let Some(member) = membership.repository(&node_id) else {
            return Ok(());
        };
        (
            *member.lifecycle(),
            member.catch_up_completed_at().is_some(),
            membership
                .ready_members()
                .map(|member| member.node_id().as_str().to_owned())
                .collect::<Vec<_>>(),
        )
    };
    if lifecycle != RepositoryLifecycle::Syncing {
        if lifecycle == RepositoryLifecycle::Ready {
            // Ready is not the end of source import. Keep draining registered source nodes after
            // promotion so a slow source cannot leave a permanent historical hole in 101.
            let progress =
                backfill::backfill_initial_repository_from_local_history(state, now).await?;
            if progress != backfill::InitialBackfillProgress::Complete {
                tracing::debug!(
                    ?progress,
                    "history source initial backfill remains in progress"
                );
            }
        }
        return Ok(());
    }
    // Catch-up validates a bounded point in time without resetting the stability window.
    let catch_up = advance_initial_catch_up(
        state,
        now,
        catch_up_completed,
        !ready_repository_ids.is_empty(),
    )
    .await?;
    match catch_up {
        backfill::InitialBackfillProgress::InProgress => Ok(()),
        backfill::InitialBackfillProgress::Complete => {
            apply_local_catch_up_result(state, &node_id, now, true).await
        }
        backfill::InitialBackfillProgress::Unavailable => {
            apply_local_catch_up_result(state, &node_id, now, false).await
        }
    }
}
async fn apply_local_catch_up_result(
    state: &AppState,
    node_id: &RepositoryNodeId,
    now: u64,
    caught_up: bool,
) -> anyhow::Result<()> {
    let update = {
        let store = state.store.lock().await;
        let Some(member) = store
            .state()
            .repository_membership
            .as_ref()
            .and_then(|membership| membership.repository(node_id))
        else {
            return Ok(());
        };
        if member.lifecycle() != &RepositoryLifecycle::Syncing {
            return Ok(());
        }
        if caught_up {
            match member.catch_up_completed_at() {
                None => Some(RepositoryMemberRuntimeUpdate::CatchUpComplete { completed_at: now }),
                Some(completed_at)
                    if now.saturating_sub(completed_at) >= READY_STABILITY_WINDOW.as_secs() =>
                {
                    Some(RepositoryMemberRuntimeUpdate::Ready { ready_at: now })
                }
                Some(_) => None,
            }
        } else {
            Some(RepositoryMemberRuntimeUpdate::CatchUpIncomplete)
        }
    };
    let Some(update) = update else {
        return Ok(());
    };
    super::super::raft_write(
        state,
        crate::state::DesiredStateCommand::UpdateRepositoryMemberRuntime(
            RepositoryMemberRuntimePatch {
                node_id: node_id.as_str().to_owned(),
                update,
            },
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("write local history repository lifecycle to Raft"))?;
    Ok(())
}
async fn known_history_source_node_ids(state: &AppState) -> Vec<String> {
    const MAX_KNOWN_HISTORY_SOURCES: usize = 4_096;
    let store = state.store.lock().await;
    store
        .state()
        .nodes
        .keys()
        .take(MAX_KNOWN_HISTORY_SOURCES)
        .cloned()
        .collect()
}
fn completed_replication_work(work: ReplicaWork, deep_verification_succeeded: bool) -> ReplicaWork {
    if work.is_deep_verification() && !deep_verification_succeeded {
        ReplicaWork::AntiEntropy
    } else {
        work
    }
}
async fn replicate_peer(
    state: &AppState,
    peer: &MeshPeerTarget,
    ready_repository_ids: &[String],
    peers: &[MeshPeerTarget],
    now: u64,
    work: ReplicaWork,
    propagate_acknowledgements: bool,
) -> anyhow::Result<bool> {
    let mut after_segment_id = None::<String>;
    let mut deep_verification_available = !work.is_deep_verification();
    loop {
        let path = after_segment_id.as_ref().map_or_else(
            || {
                format!(
                    concat!(
                        "/api/admin/_internal/history-repository/summary?",
                        "summary_version=3&deep_verification={}"
                    ),
                    work.is_deep_verification()
                )
            },
            |cursor| {
                format!("/api/admin/_internal/history-repository/summary?after_segment_id={cursor}")
            },
        );
        let remote_summary: RepositoryReplicaSummary =
            repository_direct_request(state, peer, Method::GET, &path, Vec::new()).await?;
        if work.is_deep_verification() && after_segment_id.is_none() {
            deep_verification_available = remote_summary.partitions_included;
        }
        if remote_summary.history_truncated {
            preserve_history_truncated(state, true).await?;
        }
        let requires_repair = {
            let runtime = state.repository_replica.lock().await;
            repository_blocking(|| {
                runtime.requires_repair(&remote_summary, work.is_deep_verification())
            })?
        };
        if requires_repair {
            let mut acknowledgements = Vec::new();
            let mut needs_gap_refresh = true;
            loop {
                let mut pending_segment_ids = {
                    let runtime = state.repository_replica.lock().await;
                    repository_blocking(|| {
                        runtime.missing_segment_ids(&remote_summary, work.is_deep_verification())
                    })?
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                };
                if pending_segment_ids.is_empty() && !needs_gap_refresh {
                    break;
                }
                while needs_gap_refresh || !pending_segment_ids.is_empty() {
                    needs_gap_refresh = false;
                    let repair_body = serde_json::to_vec(&RepositoryRepairRequest {
                        segment_ids: pending_segment_ids.iter().cloned().collect(),
                        response_id: None,
                    })?;
                    let repair: crate::state::history_repository::replica::RepositoryRepairBatch =
                        repository_direct_request(
                            state,
                            peer,
                            Method::POST,
                            "/api/admin/_internal/history-repository/repair",
                            repair_body,
                        )
                        .await?;
                    let response_id = repair.response_id_digest()?;
                    if repair
                        .response_id
                        .as_ref()
                        .is_some_and(|provided| provided != &response_id)
                    {
                        anyhow::bail!(
                            "repository repair response identity does not match its content"
                        );
                    }
                    if pending_segment_ids.is_empty() {
                        if !repair.segments.is_empty() {
                            anyhow::bail!(
                                "repository repair response returned unrequested segments"
                            )
                        }
                    } else {
                        let response_advances = !repair.segments.is_empty()
                            || !repair.unavailable_segment_ids.is_empty();
                        if !response_advances {
                            anyhow::bail!(concat!(
                                "repository repair response did not advance the requested ",
                                "segment set"
                            ));
                        }
                        remove_delivered_repair_segment_ids(
                            &mut pending_segment_ids,
                            repair
                                .segments
                                .iter()
                                .map(|segment| segment.wire.as_slice()),
                        )?;
                    }
                    remove_unavailable_repair_segment_ids(
                        &mut pending_segment_ids,
                        &repair.unavailable_segment_ids,
                    )?;
                    if repair.segments.is_empty() && !repair.gaps.is_empty() {
                        repository_op(&state.repository_replica, |runtime| {
                            runtime.merge_replica_gaps(&repair.gaps)
                        })
                        .await?;
                    }
                    let repair_gaps = repair.gaps;
                    for (index, segment) in repair.segments.into_iter().enumerate() {
                        if !super::identity_is_valid_for_history_replay(state, &segment.identity)
                            .await
                            .map_err(|_| {
                                anyhow::anyhow!("check repository repair segment identity")
                            })?
                        {
                            anyhow::bail!("repository repair segment identity is not pinned")
                        }
                        let mut runtime = state.repository_replica.lock().await;
                        let receipt = repository_blocking(|| {
                            runtime.receive_repair_wire_from_repository_with_gaps(
                                &state.cluster.cluster_id,
                                &segment.identity,
                                &segment.wire,
                                if index == 0 { &repair_gaps } else { &[] },
                                now,
                                ready_repository_ids,
                                &state.cluster.node_id,
                            )
                        })?;
                        acknowledgements
                            .extend(receipt.tombstone_acknowledgements().iter().cloned());
                    }
                }
            }
            if propagate_acknowledgements {
                propagate_tombstone_acknowledgements(
                    state,
                    peers,
                    ready_repository_ids,
                    acknowledgements,
                )
                .await?;
            }
            let (remaining_segment_repairs, repair_remains_after_segment_repairs) = {
                repository_op(&state.repository_replica, |runtime| {
                    Ok::<_, RepositoryRuntimeError>((
                        !runtime
                            .missing_segment_ids(&remote_summary, work.is_deep_verification())?
                            .is_empty(),
                        if work.is_deep_verification() {
                            runtime.requires_retained_repair(&remote_summary)?
                        } else {
                            runtime.requires_repair(&remote_summary, false)?
                        },
                    ))
                })
                .await?
            };
            if remaining_segment_repairs || repair_remains_after_segment_repairs {
                let restarted_tiered_backfill = {
                    repository_op(&state.repository_replica, |runtime| {
                        restart_tiered_backfill_after_incomplete_deep_repair(
                            runtime,
                            &peer.node_id,
                            work,
                            remaining_segment_repairs,
                            repair_remains_after_segment_repairs,
                        )
                    })
                    .await?
                };
                if restarted_tiered_backfill {
                    pull_peer_initial_history(state, peer, ready_repository_ids).await?;
                }
                return Ok(false);
            }
        }
        if work.is_deep_verification() && after_segment_id.is_none() {
            deep_verification_available &= repository_op(&state.repository_replica, |runtime| {
                Ok::<_, RepositoryRuntimeError>(
                    runtime.retained_summary_available(&remote_summary)
                        && runtime.retained_partitions_converged(&remote_summary)?,
                )
            })
            .await?;
        }
        let Some(next) = remote_summary.next_segment_id else {
            break;
        };
        if after_segment_id.as_deref() == Some(next.as_str()) {
            anyhow::bail!("repository summary cursor did not advance")
        }
        after_segment_id = Some(next);
    }
    Ok(deep_verification_available)
}
