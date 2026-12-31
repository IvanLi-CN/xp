use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use chrono::Utc;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Duration, Instant, MissedTickBehavior},
};

use crate::{
    http::AppState,
    uptime_monitor::{MonitorLifecycle, ServiceMonitor, slot_for},
};

use super::{
    LOCAL_UPTIME_RETENTION_SECONDS, UptimeHandle,
    retention::{
        MAINTENANCE_DRAIN_INTERVAL_SECS, MAINTENANCE_IDLE_INTERVAL_SECS,
        MAINTENANCE_INITIAL_DELAY_SECS,
    },
};

const SCHEDULED_CONCURRENCY: usize = 32;

/// Runs only exact UTC slots. Delayed ticks and restart gaps intentionally do not cause catch-up.
/// Each due monitor waits for its scheduled-concurrency permit in its own task, so a full wave
/// never blocks the one-second tick loop or the next slot.
pub(crate) fn spawn_uptime_worker(state: AppState) {
    drop(spawn_uptime_maintenance_worker(state.uptime.clone()));
    tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(SCHEDULED_CONCURRENCY));
        // Slots whose task is still waiting for the permit or the wall clock. A wall-clock step
        // can make the ticker cross the same boundary second twice; the guard rejects the second
        // task so the target is not probed twice and a gap cannot race the first task's
        // observation.
        let in_flight = Arc::new(Mutex::new(HashSet::<(String, u64)>::new()));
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
                // Acquire the in-flight guard before reading the persisted slot state, so a
                // task that settled the slot cannot release its guard between the check and the
                // insert and let this tick spawn a second task for the same slot.
                let Some(guard) =
                    InFlightSlotGuard::acquire(in_flight.clone(), monitor.monitor_id.clone(), now)
                else {
                    continue;
                };
                let uptime = state.uptime.clone();
                let observer_node_id = state.cluster.node_id.clone();
                let observer_set_node_ids = monitor.observer_policy.resolve(&all_observer_node_ids);
                if !repository_ready || !capture_ready {
                    tokio::spawn(async move {
                        let _guard = guard;
                        let settled = uptime
                            .slot_handled(&monitor.monitor_id, &observer_node_id, now)
                            .await
                            .unwrap_or_else(|error| {
                                tracing::debug!(%error, "uptime slot state could not be read");
                                false
                            });
                        if settled {
                            return;
                        }
                        record_capture_gap(
                            uptime,
                            monitor,
                            observer_node_id,
                            observer_set_node_ids,
                            now,
                        )
                        .await;
                    });
                    continue;
                }
                let slot_deadline =
                    slot_deadline(tick_instant, now_millis, now, monitor.interval_seconds);
                let permits = permits.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    let settled = uptime
                        .slot_handled(&monitor.monitor_id, &observer_node_id, now)
                        .await
                        .unwrap_or_else(|error| {
                            tracing::debug!(%error, "uptime slot state could not be read");
                            false
                        });
                    if settled {
                        return;
                    }
                    run_due_monitor(
                        uptime,
                        monitor,
                        observer_node_id,
                        observer_set_node_ids,
                        now,
                        slot_deadline,
                        permits,
                    )
                    .await;
                });
            }
        }
    });
}

fn maintenance_sleep_secs(
    result: &Result<super::retention::MaintenanceOutcome, rusqlite::Error>,
) -> u64 {
    match result {
        Ok(outcome) if outcome.needs_drain() => MAINTENANCE_DRAIN_INTERVAL_SECS,
        Ok(_) => MAINTENANCE_IDLE_INTERVAL_SECS,
        Err(error) => {
            tracing::warn!(%error, "uptime retention maintenance failed");
            MAINTENANCE_IDLE_INTERVAL_SECS
        }
    }
}

fn spawn_uptime_maintenance_worker(uptime: UptimeHandle) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(MAINTENANCE_INITIAL_DELAY_SECS)).await;
        loop {
            let now = u64::try_from(Utc::now().timestamp()).unwrap_or_default();
            let result = uptime
                .maintain_retention(now, LOCAL_UPTIME_RETENTION_SECONDS)
                .await;
            let sleep_secs = maintenance_sleep_secs(&result);
            tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
        }
    })
}

/// Marks one `(monitor, slot)` as scheduled in this process until its task finishes. The tick
/// loop re-crosses a boundary second after a wall-clock rollback, so a slot that is already
/// being handled must not spawn a second task.
pub(super) struct InFlightSlotGuard {
    in_flight: Arc<Mutex<HashSet<(String, u64)>>>,
    key: (String, u64),
}

impl InFlightSlotGuard {
    pub(super) fn acquire(
        in_flight: Arc<Mutex<HashSet<(String, u64)>>>,
        monitor_id: String,
        slot_unix_seconds: u64,
    ) -> Option<Self> {
        let key = (monitor_id, slot_unix_seconds);
        {
            let mut slots = in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !slots.insert(key.clone()) {
                return None;
            }
        }
        Some(Self { in_flight, key })
    }
}

impl Drop for InFlightSlotGuard {
    fn drop(&mut self) {
        let mut slots = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.remove(&self.key);
    }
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
    // Retry deadlines are recomputed from the current wall clock after a rollback and clamped to
    // one extra slot length past the original deadline, so a frozen or hostile wall clock cannot
    // keep this task alive forever. When the budget expires with the wall clock inside the slot
    // or past its end, the slot is settled with a capture gap; only a wall clock still before the
    // slot start is abandoned without a gap (the tick loop schedules it again if the wall clock
    // later reaches its boundary).
    let wait_cap = slot_deadline + Duration::from_secs(u64::from(monitor.interval_seconds));
    let mut deadline = slot_deadline;
    loop {
        let permit = acquire_slot_permit(&permits, deadline).await;
        let check = current_slot_check(slot_unix_seconds, slot_end_unix_seconds);
        let permit = match (permit, check) {
            (Some(permit), SlotCheck::InSlot) => permit,
            (permit, check) => {
                drop(permit);
                if !retry_or_settle_outside_slot(
                    check,
                    slot_unix_seconds,
                    slot_end_unix_seconds,
                    wait_cap,
                    &uptime,
                    &monitor,
                    &observer_node_id,
                    &observer_set_node_ids,
                )
                .await
                {
                    return;
                }
                deadline = slot_deadline_for_now(slot_unix_seconds, monitor.interval_seconds)
                    .min(wait_cap);
                continue;
            }
        };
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
            check => {
                drop(permit);
                if !retry_or_settle_outside_slot(
                    check,
                    slot_unix_seconds,
                    slot_end_unix_seconds,
                    wait_cap,
                    &uptime,
                    &monitor,
                    &observation.observer_node_id,
                    &observation.observer_set_node_ids,
                )
                .await
                {
                    return;
                }
                deadline = slot_deadline_for_now(slot_unix_seconds, monitor.interval_seconds)
                    .min(wait_cap);
            }
        }
    }
}

/// Resolves a slot check taken when the check could not run inside its slot. Returns `true` when
/// the caller should recompute the deadline and retry; `false` when the slot is settled: the
/// wall clock passed the slot end, or the retry budget expired while the wall clock was inside
/// the slot, records a capture gap. A retry budget that expires while the wall clock is still
/// before the slot start abandons without a gap because the slot has not started in wall time.
#[allow(clippy::too_many_arguments)]
async fn retry_or_settle_outside_slot(
    check: SlotCheck,
    slot_unix_seconds: u64,
    slot_end_unix_seconds: u64,
    wait_cap: Instant,
    uptime: &UptimeHandle,
    monitor: &ServiceMonitor,
    observer_node_id: &str,
    observer_set_node_ids: &[String],
) -> bool {
    let settle = |check: SlotCheck| async move {
        match check {
            SlotCheck::SlotMissed => {
                tracing::debug!(
                    monitor_id = %monitor.monitor_id,
                    "uptime slot closed before the check ran; recording a capture gap"
                );
                record_capture_gap(
                    uptime.clone(),
                    monitor.clone(),
                    observer_node_id.to_owned(),
                    observer_set_node_ids.to_vec(),
                    slot_unix_seconds,
                )
                .await;
            }
            SlotCheck::InSlot => {
                tracing::debug!(
                    monitor_id = %monitor.monitor_id,
                    "uptime retry budget exhausted inside the slot; recording a capture gap"
                );
                record_capture_gap(
                    uptime.clone(),
                    monitor.clone(),
                    observer_node_id.to_owned(),
                    observer_set_node_ids.to_vec(),
                    slot_unix_seconds,
                )
                .await;
            }
            SlotCheck::ClockBeforeSlot => {
                tracing::debug!(
                    monitor_id = %monitor.monitor_id,
                    "uptime wall clock stayed before the slot; abandoning the retry"
                );
            }
        }
    };
    match check {
        SlotCheck::InSlot => {
            if let Some(check) = settle_after_wait(SlotCheck::InSlot, Instant::now() >= wait_cap) {
                settle(check).await;
                return false;
            }
            true
        }
        SlotCheck::SlotMissed => {
            settle(SlotCheck::SlotMissed).await;
            false
        }
        SlotCheck::ClockBeforeSlot => {
            if Instant::now() >= wait_cap {
                settle(SlotCheck::ClockBeforeSlot).await;
                return false;
            }
            let check =
                wait_for_slot_open(slot_unix_seconds, slot_end_unix_seconds, wait_cap).await;
            if let Some(check) = settle_after_wait(check, Instant::now() >= wait_cap) {
                settle(check).await;
                false
            } else {
                true
            }
        }
    }
}

/// Decides whether a slot check taken after waiting for the wall clock settles the slot (returning
/// the check to record) or retries. `InSlot` retries only while the retry budget remains; once the
/// budget expires inside the slot it settles as a capture gap.
fn settle_after_wait(check: SlotCheck, cap_expired: bool) -> Option<SlotCheck> {
    match check {
        SlotCheck::InSlot if !cap_expired => None,
        check => Some(check),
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

/// Polls the wall clock in one-second steps until it reaches the slot range or passes it. A wall
/// clock step can move the slot start arbitrarily, so the wait cannot be a single timer anchored
/// to the old clock. Each sleep is bounded by `wait_cap`, so the wait never oversleeps the retry
/// budget. Returns `ClockBeforeSlot` when `wait_cap` expires before the slot opens.
async fn wait_for_slot_open(
    slot_unix_seconds: u64,
    slot_end_unix_seconds: u64,
    wait_cap: Instant,
) -> SlotCheck {
    loop {
        let check = current_slot_check(slot_unix_seconds, slot_end_unix_seconds);
        if check != SlotCheck::ClockBeforeSlot {
            return check;
        }
        if Instant::now() >= wait_cap {
            return SlotCheck::ClockBeforeSlot;
        }
        tokio::time::sleep_until((Instant::now() + Duration::from_secs(1)).min(wait_cap)).await;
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

#[cfg(test)]
mod tests {
    use super::{
        InFlightSlotGuard, LOCAL_UPTIME_RETENTION_SECONDS, MAINTENANCE_DRAIN_INTERVAL_SECS,
        MAINTENANCE_IDLE_INTERVAL_SECS, MAINTENANCE_INITIAL_DELAY_SECS, SlotCheck,
        maintenance_sleep_secs, run_due_monitor, settle_after_wait,
        spawn_uptime_maintenance_worker, wait_for_slot_open,
    };
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::Semaphore;

    #[test]
    fn settle_after_wait_records_a_gap_only_when_the_budget_expires_inside_the_slot() {
        assert_eq!(settle_after_wait(SlotCheck::InSlot, false), None);
        assert_eq!(
            settle_after_wait(SlotCheck::InSlot, true),
            Some(SlotCheck::InSlot)
        );
        assert_eq!(
            settle_after_wait(SlotCheck::SlotMissed, false),
            Some(SlotCheck::SlotMissed)
        );
        assert_eq!(
            settle_after_wait(SlotCheck::ClockBeforeSlot, true),
            Some(SlotCheck::ClockBeforeSlot)
        );
    }

    #[test]
    fn an_in_flight_slot_rejects_a_second_schedule_until_the_first_task_ends() {
        let in_flight = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let first = InFlightSlotGuard::acquire(in_flight.clone(), "monitor".to_owned(), 60)
            .expect("first schedule");
        assert!(InFlightSlotGuard::acquire(in_flight.clone(), "monitor".to_owned(), 60).is_none());
        drop(first);
        assert!(InFlightSlotGuard::acquire(in_flight.clone(), "monitor".to_owned(), 60).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_slot_open_stops_at_the_retry_cap() {
        let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
        let slot = now + 3600;
        let started = tokio::time::Instant::now();
        let wait_cap = tokio::time::Instant::now() + Duration::from_millis(10);
        assert_eq!(
            wait_for_slot_open(slot, slot + 60, wait_cap).await,
            SlotCheck::ClockBeforeSlot
        );
        assert_eq!(started.elapsed(), Duration::from_millis(10));
    }

    #[tokio::test]
    async fn an_in_slot_retry_budget_exhaustion_records_a_capture_gap() {
        let temporary = tempfile::TempDir::new().unwrap();
        let handle = super::super::UptimeHandle::load(temporary.path()).unwrap();
        let monitor = crate::uptime_monitor::ServiceMonitor {
            monitor_id: "monitor".to_owned(),
            name: "Example".to_owned(),
            target: crate::uptime_monitor::MonitorTarget::Tcping {
                host: xp_test_fixtures::primary_host().to_owned(),
                port: 443,
            },
            interval_seconds: 60,
            observer_policy: crate::uptime_monitor::ObserverPolicy {
                mode: crate::uptime_monitor::ObserverPolicyMode::Include,
                node_ids: vec!["node".to_owned()],
            },
            lifecycle: crate::uptime_monitor::MonitorLifecycle::Active,
            revision: 1,
            revision_effective_at_unix_seconds: 60,
        };
        let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
        let slot = now.saturating_sub(30);
        let permits = Arc::new(Semaphore::new(1));
        let deadline = tokio::time::Instant::now() - Duration::from_secs(61);
        run_due_monitor(
            handle.clone(),
            monitor,
            "node".to_owned(),
            vec!["node".to_owned()],
            slot,
            deadline,
            permits.clone(),
        )
        .await;
        let gaps = handle
            .capture_gaps("monitor", slot, slot + 60, 10)
            .await
            .unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].range.start_slot_unix_seconds, slot);
        assert!(
            handle
                .observations("monitor", slot, slot + 60, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(permits.available_permits(), 1);
    }

    #[test]
    fn maintenance_sleep_secs_drains_on_rows_or_free_pages_and_idles_otherwise() {
        use super::super::retention::MaintenanceOutcome;
        let idle = Ok(MaintenanceOutcome::default());
        assert_eq!(
            maintenance_sleep_secs(&idle),
            MAINTENANCE_IDLE_INTERVAL_SECS
        );
        let more_rows = Ok(MaintenanceOutcome {
            has_more_rows: true,
            ..MaintenanceOutcome::default()
        });
        assert_eq!(
            maintenance_sleep_secs(&more_rows),
            MAINTENANCE_DRAIN_INTERVAL_SECS
        );
        let more_pages = Ok(MaintenanceOutcome {
            has_more_free_pages: true,
            ..MaintenanceOutcome::default()
        });
        assert_eq!(
            maintenance_sleep_secs(&more_pages),
            MAINTENANCE_DRAIN_INTERVAL_SECS
        );
        let err = Err(rusqlite::Error::InvalidQuery);
        assert_eq!(maintenance_sleep_secs(&err), MAINTENANCE_IDLE_INTERVAL_SECS);
    }

    #[tokio::test(start_paused = true)]
    async fn maintenance_worker_prunes_after_initial_delay() {
        let dir = tempfile::TempDir::new().unwrap();
        let handle = super::super::UptimeHandle::load(dir.path()).unwrap();
        let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
        let old = now - LOCAL_UPTIME_RETENTION_SECONDS - 600;
        let obs = crate::uptime_monitor::Observation {
            monitor_id: "monitor".to_owned(),
            revision: 1,
            observer_node_id: "node".to_owned(),
            observer_set_node_ids: vec!["node".to_owned()],
            expected_observer_count: 1,
            slot_unix_seconds: old,
            observed_at_unix_seconds: old,
            outcome: crate::uptime_monitor::ObservationOutcome::Success,
            error: None,
            latency_ms: Some(xp_test_fixtures::number_value4()),
            status_code: Some(200),
            packet_loss_percent: 0,
            ad_hoc: false,
        };
        handle
            .record_with_id("old-obs".to_owned(), obs)
            .await
            .unwrap();
        handle.mark_enqueued(&["old-obs".to_owned()]).await.unwrap();

        let worker = spawn_uptime_maintenance_worker(handle.clone());
        // Let the spawned worker register its initial sleep at virtual t=0 before advancing.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(MAINTENANCE_INITIAL_DELAY_SECS - 1)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            handle
                .observations("monitor", 0, now, 10)
                .await
                .unwrap()
                .len(),
            1
        );

        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..1000 {
            if handle
                .observations("monitor", 0, now, 10)
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        worker.abort();
        assert!(
            handle
                .observations("monitor", 0, now, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
