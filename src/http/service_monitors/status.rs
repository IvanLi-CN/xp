use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Extension, Path, Query},
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

use crate::uptime_monitor::{CurrentStatus, Observation, ServiceMonitor, status_is_stale};

use super::history::{latest_complete_slot_status, status_for};
use super::{
    ApiError, AppState, HistoryQuality, MAX_HISTORY_POINTS, ObserverStatus,
    ServiceMonitorStatusResponse,
};
use crate::http::{InternalSignatureAuth, send_mesh_internal_read};
use futures_util::{StreamExt as _, stream};

/// Total wall-clock budget for monitor status observer fan-out. Keep it below the Web client's
/// 8-second read timeout so slow or unreachable peers surface as `partial` instead of aborting
/// the browser request before the response arrives.
#[cfg(not(test))]
const MONITOR_STATUS_FANOUT_TIMEOUT: Duration = Duration::from_secs(6);
#[cfg(test)]
const MONITOR_STATUS_FANOUT_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) fn monitor_status_deadline() -> Instant {
    Instant::now() + MONITOR_STATUS_FANOUT_TIMEOUT
}

pub(super) const MONITOR_FANOUT_CONCURRENCY: usize = 8;

fn fanout_wave_deadlines(start: Instant, end: Instant, count: usize) -> Vec<Instant> {
    let budget_nanos = end.saturating_duration_since(start).as_nanos();
    let count = u128::try_from(count).unwrap_or(u128::MAX).max(1);
    let waves = count.div_ceil(MONITOR_FANOUT_CONCURRENCY as u128);
    (0..count)
        .map(|index| {
            let wave = index / MONITOR_FANOUT_CONCURRENCY as u128 + 1;
            let nanos = budget_nanos.saturating_mul(wave) / waves;
            start + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
        })
        .collect()
}

/// Allocate one cumulative deadline per concurrency wave so a hanging early wave cannot consume
/// the whole list budget and starve later monitors, while healthy peers still get a usable slice.
pub(super) fn monitor_list_fanout_deadlines(count: usize) -> Vec<Instant> {
    let started = Instant::now();
    fanout_wave_deadlines(started, started + MONITOR_STATUS_FANOUT_TIMEOUT, count)
}

pub(super) struct MonitorStatusSnapshot {
    pub(super) quality: HistoryQuality,
    pub(super) latest: Option<Observation>,
    pub(super) latest_by_observer: BTreeMap<String, Observation>,
    pub(super) observer_node_ids: Vec<String>,
    pub(super) unreachable_node_ids: Vec<String>,
    pub(super) status: CurrentStatus,
    pub(super) stale: bool,
}

/// Computes monitor status from the newest complete slot across every reachable observer.
pub(super) async fn monitor_status_snapshot(
    state: &AppState,
    monitor: &ServiceMonitor,
    now: u64,
    fanout_deadline: Instant,
) -> Result<MonitorStatusSnapshot, ApiError> {
    let observer_node_ids = super::observer_node_ids(state, monitor).await;
    let start = now.saturating_sub(u64::from(monitor.interval_seconds).saturating_mul(2));
    let local_node_id = state.cluster.node_id.clone();
    let mut observations = state
        .uptime
        .observations(
            &monitor.monitor_id,
            start,
            now,
            MAX_HISTORY_POINTS.saturating_mul(32),
        )
        .await
        .map_err(super::storage_error)?;
    let remote_observer_ids = observer_node_ids
        .iter()
        .filter(|node_id| **node_id != local_node_id)
        .cloned()
        .collect::<Vec<_>>();
    let mut unreachable_node_ids = Vec::new();
    if !remote_observer_ids.is_empty() {
        let nodes = {
            let store = state.store.lock().await;
            store.list_nodes()
        };
        let monitor_id = monitor.monitor_id.clone();
        let observer_deadlines =
            fanout_wave_deadlines(Instant::now(), fanout_deadline, remote_observer_ids.len());
        let results = stream::iter(
            remote_observer_ids
                .iter()
                .cloned()
                .zip(observer_deadlines)
                .map(|(node_id, observer_deadline)| {
                    let monitor_id = monitor_id.clone();
                    let node = nodes.iter().find(|node| node.node_id == node_id).cloned();
                    async move {
                        let Some(node) = node else {
                            return (node_id, None);
                        };
                        let remaining = observer_deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return (node_id, None);
                        }
                        let expected_node_id = node_id.clone();
                        let payload = tokio::time::timeout(remaining, async move {
                            let path = local_monitor_observations_path(&monitor_id, start, now);
                            let response = send_mesh_internal_read(
                                state,
                                &state.mesh_client,
                                &node,
                                path,
                                remaining,
                            )
                            .await;
                            match response {
                                Ok(response) if response.status().is_success() => {
                                    remote_monitor_observations(
                                        response
                                            .json::<LocalMonitorObservationsResponse>()
                                            .await
                                            .ok(),
                                        &monitor_id,
                                        &expected_node_id,
                                    )
                                }
                                _ => None,
                            }
                        })
                        .await
                        .ok()
                        .flatten();
                        (node_id, payload)
                    }
                }),
        )
        .buffer_unordered(MONITOR_FANOUT_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
        for (node_id, remote_observations) in results {
            match remote_observations {
                Some(remote_observations) => observations.extend(remote_observations),
                None => unreachable_node_ids.push(node_id),
            }
        }
    }
    unreachable_node_ids.sort();
    unreachable_node_ids.dedup();
    let quality = if remote_observer_ids.is_empty() {
        HistoryQuality::LocalOnly
    } else if unreachable_node_ids.is_empty() {
        HistoryQuality::Complete
    } else {
        HistoryQuality::Partial
    };
    Ok(monitor_status_snapshot_from_parts_with_quality(
        monitor,
        now,
        observer_node_ids,
        &observations,
        quality,
        unreachable_node_ids,
    ))
}

fn local_monitor_observations_path(monitor_id: &str, start: u64, now: u64) -> String {
    format!(
        concat!(
            "/api/admin/_internal/monitors/{monitor_id}/observations/local",
            "?start={start}&end={now}"
        ),
        monitor_id = monitor_id,
        start = start,
        now = now,
    )
}

fn remote_monitor_observations(
    payload: Option<LocalMonitorObservationsResponse>,
    monitor_id: &str,
    node_id: &str,
) -> Option<Vec<Observation>> {
    payload
        .filter(|payload| payload.monitor_id == monitor_id && payload.node_id == node_id)
        .map(|payload| payload.observations)
}

fn monitor_status_snapshot_from_parts_with_quality(
    monitor: &ServiceMonitor,
    now: u64,
    observer_node_ids: Vec<String>,
    local_observations: &[Observation],
    initial_quality: HistoryQuality,
    unreachable_node_ids: Vec<String>,
) -> MonitorStatusSnapshot {
    let start = now.saturating_sub(u64::from(monitor.interval_seconds).saturating_mul(2));
    let local_in_window = local_observations
        .iter()
        .filter(|observation| {
            observation.observed_at_unix_seconds >= start
                && observation.observed_at_unix_seconds <= now
        })
        .cloned();
    let (latest_by_observer, recent_observations) =
        merged_status_observations(monitor, local_in_window);
    let mut quality = initial_quality;
    let latest = observer_node_ids
        .iter()
        .filter_map(|node_id| latest_by_observer.get(node_id))
        .max_by_key(|observation| {
            (
                observation.observed_at_unix_seconds,
                observation.slot_unix_seconds,
            )
        })
        .cloned();
    let stale = status_is_stale(
        latest
            .as_ref()
            .map(|observation| observation.observed_at_unix_seconds),
        now,
        monitor.interval_seconds,
    );
    let (status, latest_slot_complete) =
        latest_complete_slot_status(recent_observations, now, monitor.interval_seconds);
    if !latest_slot_complete && quality != HistoryQuality::LocalOnly {
        quality = HistoryQuality::Partial;
    }
    MonitorStatusSnapshot {
        quality,
        latest,
        latest_by_observer,
        observer_node_ids,
        unreachable_node_ids,
        status,
        stale,
    }
}

pub(super) async fn admin_get_service_monitor_status(
    Extension(state): Extension<AppState>,
    Path(monitor_id): Path<String>,
) -> Result<Json<ServiceMonitorStatusResponse>, ApiError> {
    let monitor = super::monitor_for(&state, &monitor_id).await?;
    let now = super::now_unix_seconds();
    let fanout_deadline = monitor_status_deadline();
    let snapshot = monitor_status_snapshot(&state, &monitor, now, fanout_deadline).await?;
    let observers = snapshot
        .observer_node_ids
        .iter()
        .cloned()
        .map(|node_id| {
            let latest = snapshot.latest_by_observer.get(&node_id).cloned();
            let stale = status_is_stale(
                latest
                    .as_ref()
                    .map(|observation| observation.observed_at_unix_seconds),
                now,
                monitor.interval_seconds,
            );
            ObserverStatus {
                state: status_for(latest.clone().into_iter().collect(), stale),
                latest,
                icmp_supported: (node_id == state.cluster.node_id)
                    .then(crate::uptime_runtime::icmp_supported),
                node_id,
            }
        })
        .collect::<Vec<_>>();
    Ok(Json(ServiceMonitorStatusResponse {
        partial: !snapshot.unreachable_node_ids.is_empty(),
        unreachable_node_ids: snapshot.unreachable_node_ids.clone(),
        freshness_seconds: snapshot
            .latest
            .as_ref()
            .map(|observation| now.saturating_sub(observation.observed_at_unix_seconds)),
        stale: snapshot.stale,
        status: snapshot.status,
        monitor_id,
        quality: snapshot.quality,
        observers,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct LocalMonitorObservationsQuery {
    start: u64,
    end: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct LocalMonitorObservationsResponse {
    pub monitor_id: String,
    pub node_id: String,
    pub observations: Vec<Observation>,
}

pub(super) async fn admin_internal_local_monitor_observations(
    Extension(state): Extension<AppState>,
    Path(monitor_id): Path<String>,
    Query(query): Query<LocalMonitorObservationsQuery>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<LocalMonitorObservationsResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    if query.start > query.end {
        return Err(ApiError::invalid_request("start must not be after end"));
    }
    let observations = state
        .uptime
        .observations(
            &monitor_id,
            query.start,
            query.end,
            MAX_HISTORY_POINTS.saturating_mul(32),
        )
        .await
        .map_err(super::storage_error)?;
    Ok(Json(LocalMonitorObservationsResponse {
        monitor_id,
        node_id: state.cluster.node_id.clone(),
        observations,
    }))
}

fn merged_status_observations(
    monitor: &ServiceMonitor,
    local_observations: impl IntoIterator<Item = Observation>,
) -> (BTreeMap<String, Observation>, Vec<Observation>) {
    let mut latest_by_observer = BTreeMap::new();
    let mut observations_by_key = BTreeMap::new();
    for observation in local_observations {
        insert_status_observation(
            &mut latest_by_observer,
            &mut observations_by_key,
            &monitor.monitor_id,
            observation,
        );
    }
    (
        latest_by_observer,
        observations_by_key.into_values().collect(),
    )
}

fn insert_status_observation(
    latest_by_observer: &mut BTreeMap<String, Observation>,
    observations_by_key: &mut BTreeMap<(String, u64, u64), Observation>,
    monitor_id: &str,
    observation: Observation,
) {
    if observation.monitor_id != monitor_id || observation.ad_hoc {
        return;
    }
    insert_latest_observation(latest_by_observer, observation.clone());
    let key = (
        observation.observer_node_id.clone(),
        observation.revision,
        observation.slot_unix_seconds,
    );
    if observations_by_key.get(&key).is_none_or(|current| {
        observation.observed_at_unix_seconds >= current.observed_at_unix_seconds
    }) {
        observations_by_key.insert(key, observation);
    }
}

pub(super) fn insert_latest_observation(
    latest_by_observer: &mut BTreeMap<String, Observation>,
    observation: Observation,
) {
    let should_replace = latest_by_observer
        .get(&observation.observer_node_id)
        .is_none_or(|current| {
            (
                observation.observed_at_unix_seconds,
                observation.slot_unix_seconds,
            ) >= (current.observed_at_unix_seconds, current.slot_unix_seconds)
        });
    if should_replace {
        latest_by_observer.insert(observation.observer_node_id.clone(), observation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uptime_monitor::ObservationOutcome;

    fn observation(monitor_id: &str, node_id: &str) -> Observation {
        Observation {
            monitor_id: monitor_id.to_owned(),
            revision: 1,
            observer_node_id: node_id.to_owned(),
            observer_set_node_ids: vec![node_id.to_owned()],
            expected_observer_count: 1,
            slot_unix_seconds: 60,
            observed_at_unix_seconds: 60,
            outcome: ObservationOutcome::Success,
            error: None,
            latency_ms: Some(xp_test_fixtures::number_value10()),
            status_code: Some(200),
            packet_loss_percent: 0,
            ad_hoc: false,
        }
    }

    #[test]
    fn list_fanout_deadlines_are_monotonic_and_bounded() {
        let deadlines = monitor_list_fanout_deadlines(25);
        let now = Instant::now();
        assert_eq!(deadlines.len(), 25);
        assert!(deadlines.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(deadlines[0].saturating_duration_since(now) > Duration::from_millis(100));
        assert!(deadlines[24].saturating_duration_since(now) <= MONITOR_STATUS_FANOUT_TIMEOUT);
    }

    #[test]
    fn remote_observations_require_matching_monitor_and_node() {
        fn payload() -> LocalMonitorObservationsResponse {
            LocalMonitorObservationsResponse {
                monitor_id: "monitor-1".to_owned(),
                node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
                observations: vec![observation("monitor-1", "node-1")],
            }
        }
        let parsed = remote_monitor_observations(
            Some(payload()),
            "monitor-1",
            xp_test_fixtures::identifier_ulid_a(),
        );
        assert_eq!(parsed.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            remote_monitor_observations(
                Some(payload()),
                "monitor-2",
                xp_test_fixtures::identifier_ulid_a()
            ),
            None
        );
        assert_eq!(
            remote_monitor_observations(
                Some(payload()),
                "monitor-1",
                xp_test_fixtures::identifier_ulid_b()
            ),
            None
        );
        assert_eq!(
            remote_monitor_observations(None, "monitor-1", xp_test_fixtures::identifier_ulid_a()),
            None
        );
    }
}
