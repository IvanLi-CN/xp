use std::sync::Arc;

use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Duration, Instant, MissedTickBehavior},
};

use crate::{
    http::AppState,
    uptime_monitor::{MonitorLifecycle, ServiceMonitor, slot_for},
};

const SCHEDULED_CONCURRENCY: usize = 32;

/// Runs only exact UTC slots. Delayed ticks and restart gaps intentionally do not cause catch-up.
pub(crate) fn spawn_uptime_worker(state: AppState) {
    tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(SCHEDULED_CONCURRENCY));
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let tick = Instant::now();
            let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or_default();
            let (monitors, all_observer_node_ids) = {
                let store = state.store.lock().await;
                (
                    store.list_service_monitors(),
                    store
                        .list_nodes()
                        .into_iter()
                        .map(|node| node.node_id)
                        .collect::<Vec<_>>(),
                )
            };
            let repository_ready = repository_capture_ready(&state).await;
            let capture_ready = state
                .uptime
                .capture_state()
                .await
                .map(|capture| !capture.suspended)
                .unwrap_or_else(|error| {
                    tracing::debug!(%error, "uptime capture state could not be read");
                    false
                });
            for monitor in monitors {
                if !is_scheduled_on_local_node(&monitor, &state.cluster.node_id, now) {
                    continue;
                }
                let uptime = state.uptime.clone();
                let observer_node_id = state.cluster.node_id.clone();
                let observer_set_node_ids = monitor.observer_policy.resolve(&all_observer_node_ids);
                if !repository_ready || !capture_ready {
                    match uptime
                        .record_capture_gap(&monitor, observer_node_id, observer_set_node_ids, now)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => tracing::warn!(
                            monitor_id = %monitor.monitor_id,
                            "uptime capture gap backlog is suspended"
                        ),
                        Err(error) => {
                            tracing::debug!(error = %error, "persist uptime capture gap failed")
                        }
                    }
                    continue;
                }
                let slot_deadline = tick + Duration::from_secs(u64::from(monitor.interval_seconds));
                let Some(permit) = acquire_slot_permit(&permits, slot_deadline).await else {
                    tracing::debug!(
                        monitor_id = %monitor.monitor_id,
                        "uptime scheduled concurrency stayed exhausted through the slot"
                    );
                    match uptime
                        .record_capture_gap(&monitor, observer_node_id, observer_set_node_ids, now)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => tracing::warn!(
                            monitor_id = %monitor.monitor_id,
                            "uptime capture gap backlog is suspended"
                        ),
                        Err(error) => {
                            tracing::debug!(error = %error, "persist uptime capacity gap failed")
                        }
                    }
                    continue;
                };
                tokio::spawn(async move {
                    let _permit = permit;
                    let observation = uptime
                        .run(
                            &monitor,
                            observer_node_id,
                            observer_set_node_ids,
                            now,
                            false,
                        )
                        .await;
                    if let Err(error) = uptime.record(observation).await {
                        tracing::debug!(error = %error, "persist uptime observation failed");
                    }
                });
            }
        }
    });
}

/// Waits for a scheduled-concurrency permit until the slot's next boundary. Monitors that are
/// due in the same slot queue behind the per-node concurrency cap instead of being dropped;
/// only a slot that still has no permit at its boundary becomes a persisted capture gap.
pub(super) async fn acquire_slot_permit(
    permits: &Arc<Semaphore>,
    slot_deadline: Instant,
) -> Option<OwnedSemaphorePermit> {
    tokio::time::timeout_at(slot_deadline, permits.clone().acquire_owned())
        .await
        .ok()?
        .ok()
}

async fn repository_capture_ready(state: &AppState) -> bool {
    let store = state.store.lock().await;
    store
        .state()
        .repository_membership
        .as_ref()
        .is_some_and(|membership| membership.ready_members().next().is_some())
}

pub(super) fn is_scheduled_on_local_node(
    monitor: &ServiceMonitor,
    local_node_id: &str,
    now_unix_seconds: u64,
) -> bool {
    monitor.lifecycle == MonitorLifecycle::Active
        && monitor.revision_effective_at_unix_seconds <= now_unix_seconds
        && monitor
            .observer_policy
            .resolve(std::slice::from_ref(&local_node_id.to_owned()))
            .iter()
            .any(|node_id| node_id == local_node_id)
        && slot_for(now_unix_seconds, monitor.interval_seconds) == now_unix_seconds
}
