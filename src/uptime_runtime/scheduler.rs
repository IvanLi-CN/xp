use std::sync::Arc;

use chrono::Utc;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Duration, Instant, MissedTickBehavior},
};

use crate::{
    http::AppState,
    uptime_monitor::{MonitorLifecycle, ServiceMonitor, slot_for},
};

use super::UptimeHandle;

const SCHEDULED_CONCURRENCY: usize = 32;

/// Runs only exact UTC slots. Delayed ticks and restart gaps intentionally do not cause catch-up.
/// Each due monitor waits for its scheduled-concurrency permit in its own task, so a full wave
/// never blocks the one-second tick loop or the next slot.
pub(crate) fn spawn_uptime_worker(state: AppState) {
    tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(SCHEDULED_CONCURRENCY));
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            // Sample the wall clock first so a preemption between the two calls can only make
            // the deadline late, never early; the slot-boundary guards reject late starts.
            let utc_now = Utc::now();
            let tick_instant = Instant::now();
            let now = u64::try_from(utc_now.timestamp()).unwrap_or_default();
            let now_millis = utc_now.timestamp_millis();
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
                    tokio::spawn(record_capture_gap(
                        uptime,
                        monitor,
                        observer_node_id,
                        observer_set_node_ids,
                        now,
                    ));
                    continue;
                }
                let slot_deadline =
                    slot_deadline(tick_instant, now_millis, now, monitor.interval_seconds);
                tokio::spawn(run_due_monitor(
                    uptime,
                    monitor,
                    observer_node_id,
                    observer_set_node_ids,
                    now,
                    slot_deadline,
                    permits.clone(),
                ));
            }
        }
    });
}

/// Runs one due monitor: waits for a scheduled-concurrency permit until the UTC slot boundary,
/// then executes the check; a monitor that still has no permit at the boundary persists a
/// capture gap for the slot instead of being dropped silently. A wall clock that sits before the
/// slot start waits for the slot to open on the wall clock instead of recording a gap for a slot
/// that has not started, because the tick loop only schedules exact boundary seconds.
pub(super) async fn run_due_monitor(
    uptime: UptimeHandle,
    monitor: ServiceMonitor,
    observer_node_id: String,
    observer_set_node_ids: Vec<String>,
    slot_unix_seconds: u64,
    slot_deadline: Instant,
    permits: Arc<Semaphore>,
) {
    let slot_end_unix_seconds =
        slot_unix_seconds.saturating_add(u64::from(monitor.interval_seconds));
    // The monotonic permit wait may be anchored to a wall clock that was later stepped backwards.
    // Cap the retry at one extra slot length so a frozen wall clock cannot spin this task forever.
    let wait_cap = slot_deadline + Duration::from_secs(u64::from(monitor.interval_seconds));
    let mut deadline = slot_deadline;
    loop {
        let permit = acquire_slot_permit(&permits, deadline).await;
        let Some(permit) = permit else {
            let missed = Instant::now() >= wait_cap
                || current_slot_check(slot_unix_seconds, slot_end_unix_seconds)
                    == SlotCheck::SlotMissed;
            if missed {
                tracing::debug!(
                    monitor_id = %monitor.monitor_id,
                    "uptime scheduled concurrency stayed exhausted through the slot"
                );
                record_capture_gap(
                    uptime,
                    monitor,
                    observer_node_id,
                    observer_set_node_ids,
                    slot_unix_seconds,
                )
                .await;
                return;
            }
            if current_slot_check(slot_unix_seconds, slot_end_unix_seconds)
                == SlotCheck::ClockBeforeSlot
            {
                wait_for_slot_open(slot_unix_seconds, slot_end_unix_seconds).await;
            }
            deadline = slot_deadline_for_now(slot_unix_seconds, monitor.interval_seconds);
            continue;
        };
        match current_slot_check(slot_unix_seconds, slot_end_unix_seconds) {
            SlotCheck::InSlot => {}
            SlotCheck::ClockBeforeSlot => {
                drop(permit);
                if wait_for_slot_open(slot_unix_seconds, slot_end_unix_seconds).await
                    == SlotCheck::SlotMissed
                {
                    record_capture_gap(
                        uptime,
                        monitor,
                        observer_node_id,
                        observer_set_node_ids,
                        slot_unix_seconds,
                    )
                    .await;
                    return;
                }
                deadline = slot_deadline_for_now(slot_unix_seconds, monitor.interval_seconds);
                continue;
            }
            SlotCheck::SlotMissed => {
                drop(permit);
                tracing::debug!(
                    monitor_id = %monitor.monitor_id,
                    "uptime slot closed before the check started"
                );
                record_capture_gap(
                    uptime,
                    monitor,
                    observer_node_id,
                    observer_set_node_ids,
                    slot_unix_seconds,
                )
                .await;
                return;
            }
        }
        let observation = uptime
            .run(
                &monitor,
                observer_node_id.clone(),
                observer_set_node_ids.clone(),
                slot_unix_seconds,
                false,
            )
            .await;
        match classify_slot_instant(
            slot_unix_seconds,
            slot_end_unix_seconds,
            observation.observed_at_unix_seconds,
        ) {
            SlotCheck::InSlot => {
                if let Err(error) = uptime.record(observation).await {
                    tracing::debug!(error = %error, "persist uptime observation failed");
                }
                return;
            }
            SlotCheck::ClockBeforeSlot => {
                drop(permit);
                if wait_for_slot_open(slot_unix_seconds, slot_end_unix_seconds).await
                    == SlotCheck::SlotMissed
                {
                    record_capture_gap(
                        uptime,
                        monitor,
                        observation.observer_node_id,
                        observation.observer_set_node_ids,
                        slot_unix_seconds,
                    )
                    .await;
                    return;
                }
                deadline = slot_deadline_for_now(slot_unix_seconds, monitor.interval_seconds);
                continue;
            }
            SlotCheck::SlotMissed => {
                drop(permit);
                tracing::debug!(
                    monitor_id = %monitor.monitor_id,
                    "uptime check ran outside its slot; recording a capture gap"
                );
                record_capture_gap(
                    uptime,
                    monitor,
                    observation.observer_node_id,
                    observation.observer_set_node_ids,
                    slot_unix_seconds,
                )
                .await;
                return;
            }
        }
    }
}

async fn record_capture_gap(
    uptime: UptimeHandle,
    monitor: ServiceMonitor,
    observer_node_id: String,
    observer_set_node_ids: Vec<String>,
    slot_unix_seconds: u64,
) {
    match uptime
        .record_capture_gap(
            &monitor,
            observer_node_id,
            observer_set_node_ids,
            slot_unix_seconds,
        )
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
}

/// Milliseconds from `now_millis` until the UTC slot ending at `slot_end_unix_seconds` closes.
/// The permit wait never crosses into the next slot, so a late observation cannot carry the old
/// slot together with an `observed_at` inside the following slot.
pub(super) fn slot_remaining_millis(now_millis: i64, slot_end_unix_seconds: u64) -> u64 {
    let end_millis = i64::try_from(slot_end_unix_seconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    u64::try_from(end_millis.saturating_sub(now_millis).max(0)).unwrap_or_default()
}

pub(super) fn slot_deadline(
    tick_instant: Instant,
    now_millis: i64,
    slot_unix_seconds: u64,
    interval_seconds: u32,
) -> Instant {
    let slot_end_unix_seconds = slot_unix_seconds.saturating_add(u64::from(interval_seconds));
    tick_instant + Duration::from_millis(slot_remaining_millis(now_millis, slot_end_unix_seconds))
}

/// Recomputes the slot boundary deadline from the current wall clock and monotonic instant, for
/// retries after a wall-clock step moved the boundary relative to the original deadline.
fn slot_deadline_for_now(slot_unix_seconds: u64, interval_seconds: u32) -> Instant {
    let now_millis = Utc::now().timestamp_millis();
    slot_deadline(
        Instant::now(),
        now_millis,
        slot_unix_seconds,
        interval_seconds,
    )
}

/// Polls the wall clock in bounded steps until it reaches the slot range or passes it. A wall
/// clock step can move the slot start arbitrarily, so the wait cannot be a single timer anchored
/// to the old clock.
async fn wait_for_slot_open(slot_unix_seconds: u64, slot_end_unix_seconds: u64) -> SlotCheck {
    const POLL_SECONDS: u64 = 1;
    loop {
        match current_slot_check(slot_unix_seconds, slot_end_unix_seconds) {
            SlotCheck::ClockBeforeSlot => {
                let now = u64::try_from(Utc::now().timestamp()).unwrap_or_default();
                let step = slot_unix_seconds.saturating_sub(now).clamp(1, POLL_SECONDS);
                tokio::time::sleep(Duration::from_secs(step)).await;
            }
            check => return check,
        }
    }
}

/// Waits for a scheduled-concurrency permit until the UTC slot boundary. Monitors that are due in
/// the same slot queue behind the per-node concurrency cap instead of being dropped; only a slot
/// that still has no permit at its boundary becomes a persisted capture gap.
pub(super) async fn acquire_slot_permit(
    permits: &Arc<Semaphore>,
    slot_deadline: Instant,
) -> Option<OwnedSemaphorePermit> {
    let permit = tokio::time::timeout_at(slot_deadline, permits.clone().acquire_owned())
        .await
        .ok()?
        .ok()?;
    // `timeout_at` polls the inner future before its timer, so a permit that is already free or
    // released at/after the deadline can still come back as `Ok`. Never let a slot start after
    // its boundary.
    if Instant::now() >= slot_deadline {
        return None;
    }
    Some(permit)
}

/// Classifies a wall-clock instant against a UTC slot range. A time before the slot means the
/// clock stepped backwards; the slot may still be scheduled when the clock reaches it, so it
/// must not become a capture gap. A time at or after the slot end means the slot was missed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotCheck {
    InSlot,
    ClockBeforeSlot,
    SlotMissed,
}

fn current_slot_check(slot_unix_seconds: u64, slot_end_unix_seconds: u64) -> SlotCheck {
    classify_slot_instant(
        slot_unix_seconds,
        slot_end_unix_seconds,
        u64::try_from(Utc::now().timestamp()).unwrap_or_default(),
    )
}

pub(super) fn classify_slot_instant(
    slot_unix_seconds: u64,
    slot_end_unix_seconds: u64,
    now_unix_seconds: u64,
) -> SlotCheck {
    if slot_contains(slot_unix_seconds, slot_end_unix_seconds, now_unix_seconds) {
        SlotCheck::InSlot
    } else if now_unix_seconds < slot_unix_seconds {
        SlotCheck::ClockBeforeSlot
    } else {
        SlotCheck::SlotMissed
    }
}

pub(super) fn slot_contains(
    slot_unix_seconds: u64,
    slot_end_unix_seconds: u64,
    now_unix_seconds: u64,
) -> bool {
    (slot_unix_seconds..slot_end_unix_seconds).contains(&now_unix_seconds)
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
