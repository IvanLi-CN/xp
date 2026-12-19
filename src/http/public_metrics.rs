//! Anonymous, bounded status card data for the public XP project card.
//!
//! The response contains only the current cluster node names, a 24-hour hourly
//! uptime strip per node, and 24 hourly cluster traffic totals. It never includes
//! node ids, addresses, user data, credentials, or raw resource samples.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Timelike as _, Utc};
use futures_util::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{
    control_plane_mesh::MeshAwareHttpClient,
    domain::Node,
    node_history::{TrafficReport, TrafficSeriesPoint, TrafficWindow},
    node_runtime::{
        NodeRuntimeHistorySlot, RUNTIME_ROLE_XP_PROXY, RuntimeStatus, RuntimeSummaryStatus,
    },
};

use super::{AppState, CLUSTER_RUNTIME_FANOUT_TIMEOUT};

pub(super) const XP_PUBLIC_METRICS_PATH: &str = "/api/public/metrics/v1/xp";
pub(super) const XP_PUBLIC_BLOG_ORIGINS: [&str; 2] =
    ["https://ivanli.cc", "https://console.ivanli.cc"];

const CACHE_TTL: Duration = Duration::from_secs(15);
const RUNTIME_FANOUT_CONCURRENCY: usize = 4;
const HOURS: usize = 24;
const FIVE_MINUTE_BUCKETS_PER_HOUR: usize = 12;
const FIVE_MINUTE_SECONDS: i64 = 5 * 60;
const PUBLIC_COMPONENT_ORDER: [&str; 5] =
    ["xp", "xray", RUNTIME_ROLE_XP_PROXY, "cloudflared", "ddns"];

pub(super) fn router() -> Router {
    Router::new().route("/public/metrics/v1/xp", get(public_xp_metrics))
}

#[derive(Clone, Default)]
pub(crate) struct XpPublicMetricsCache {
    inner: Arc<Mutex<Option<CachedXpPublicMetrics>>>,
}

type CachedXpPublicMetrics = (Instant, Arc<XpPublicMetricsResponse>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PublicNodeStatus {
    Up,
    Degraded,
    Down,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
struct PublicNodeComponentStatus {
    name: String,
    status: PublicNodeStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
struct PublicNodeMetrics {
    name: String,
    uptime_24h: Vec<PublicNodeStatus>,
    components_24h: Vec<Vec<PublicNodeComponentStatus>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
struct PublicTrafficHour {
    start_at: String,
    total_bytes: Option<u64>,
    complete: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
struct XpPublicMetricsResponse {
    kind: &'static str,
    observed_at: String,
    nodes: Vec<PublicNodeMetrics>,
    traffic_24h: Vec<PublicTrafficHour>,
}

#[derive(Debug, Deserialize)]
struct RuntimeSnapshotResponse {
    recent_slots: Vec<NodeRuntimeHistorySlot>,
}

#[derive(Debug, Clone, Copy)]
struct TrafficPointSnapshot {
    total_bytes: Option<u64>,
    complete: bool,
}

#[derive(Debug, Clone)]
struct RuntimeSlotSnapshot {
    status: RuntimeSummaryStatus,
    components: BTreeMap<String, RuntimeStatus>,
}

async fn public_xp_metrics(Extension(state): Extension<AppState>) -> Response {
    let response = load_or_build(&state).await;
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(response),
    )
        .into_response()
}

async fn load_or_build(state: &AppState) -> XpPublicMetricsResponse {
    let mut cached = state.public_metrics_cache.inner.lock().await;
    if let Some((at, response)) = cached.as_ref()
        && at.elapsed() < CACHE_TTL
    {
        return (**response).clone();
    }
    let response = Arc::new(build_public_metrics(state, Utc::now()).await);
    *cached = Some((Instant::now(), response.clone()));
    (*response).clone()
}

async fn build_public_metrics(state: &AppState, now: DateTime<Utc>) -> XpPublicMetricsResponse {
    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let local_node_id = state.cluster.node_id.clone();
    let client = state.mesh_client.clone();
    let runtime_slots = stream::iter(nodes.iter().cloned().map(|node| {
        let state = state.clone();
        let client = client.clone();
        let local_node_id = local_node_id.clone();
        async move {
            let slots = if node.node_id == local_node_id {
                state.node_runtime.snapshot(0).await.recent_slots
            } else {
                read_remote_runtime_slots(&state, &client, &node).await
            };
            (node.node_id.clone(), slots)
        }
    }))
    .buffer_unordered(RUNTIME_FANOUT_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;
    let mut slots_by_node = BTreeMap::from_iter(runtime_slots);

    let window_end = floor_to_five_minutes(now);
    let hour_starts = (0..HOURS as i64)
        .map(|index| window_end - ChronoDuration::hours(HOURS as i64 - index))
        .collect::<Vec<_>>();

    let public_nodes = nodes
        .iter()
        .map(|node| {
            let slots = slots_by_node.remove(&node.node_id).unwrap_or_default();
            let slots_by_instant = slots_by_instant(&slots);
            PublicNodeMetrics {
                name: node.node_name.trim().to_string(),
                uptime_24h: hour_starts
                    .iter()
                    .map(|start| aggregate_hour_status(&slots_by_instant, *start))
                    .collect(),
                components_24h: hour_starts
                    .iter()
                    .map(|start| aggregate_hour_components(&slots_by_instant, *start))
                    .collect(),
            }
        })
        .collect::<Vec<_>>();

    let traffic_24h = build_traffic_hours(state, &nodes, &hour_starts, now).await;

    XpPublicMetricsResponse {
        kind: "xp",
        observed_at: rfc3339_seconds(now),
        nodes: public_nodes,
        traffic_24h,
    }
}

async fn read_remote_runtime_slots(
    state: &AppState,
    client: &MeshAwareHttpClient,
    node: &Node,
) -> Vec<NodeRuntimeHistorySlot> {
    if node.api_base_url.trim().is_empty() {
        return Vec::new();
    }
    let response = match super::mesh::send_mesh_internal_read(
        state,
        client,
        node,
        "/api/admin/_internal/nodes/runtime/local?events_limit=0".to_string(),
        CLUSTER_RUNTIME_FANOUT_TIMEOUT,
    )
    .await
    {
        Ok(response) if response.status().is_success() => response,
        _ => return Vec::new(),
    };
    response
        .json::<RuntimeSnapshotResponse>()
        .await
        .map(|snapshot| snapshot.recent_slots)
        .unwrap_or_default()
}

async fn build_traffic_hours(
    state: &AppState,
    nodes: &[Node],
    hour_starts: &[DateTime<Utc>],
    now: DateTime<Utc>,
) -> Vec<PublicTrafficHour> {
    let mut reports = Vec::with_capacity(nodes.len());
    for node in nodes {
        let report = state
            .node_history
            .node_traffic_report(&node.node_id, TrafficWindow::Hours24, now)
            .await;
        reports.push(report.map(traffic_points_by_instant));
    }

    aggregate_traffic_hours(&reports, hour_starts)
}

fn aggregate_traffic_hours(
    reports: &[Option<BTreeMap<i64, TrafficPointSnapshot>>],
    hour_starts: &[DateTime<Utc>],
) -> Vec<PublicTrafficHour> {
    hour_starts
        .iter()
        .map(|start| {
            let mut total_bytes: Option<u64> = None;
            let mut complete = true;
            for bucket in 0..FIVE_MINUTE_BUCKETS_PER_HOUR {
                let step_start = *start + ChronoDuration::minutes((bucket * 5) as i64);
                for report in reports {
                    let point = report
                        .as_ref()
                        .and_then(|points| points.get(&step_start.timestamp()));
                    match point {
                        Some(point) if point.total_bytes.is_some() => {
                            let value = point.total_bytes.unwrap_or_default();
                            total_bytes = Some(total_bytes.unwrap_or(0).saturating_add(value));
                            complete &= point.complete;
                        }
                        _ => complete = false,
                    }
                }
            }
            PublicTrafficHour {
                start_at: rfc3339_seconds(*start),
                total_bytes,
                complete: complete && total_bytes.is_some(),
            }
        })
        .collect()
}

fn traffic_points_by_instant(report: TrafficReport) -> BTreeMap<i64, TrafficPointSnapshot> {
    report
        .current
        .into_iter()
        .filter_map(traffic_point_snapshot)
        .collect()
}

fn traffic_point_snapshot(point: TrafficSeriesPoint) -> Option<(i64, TrafficPointSnapshot)> {
    let start = DateTime::parse_from_rfc3339(&point.start_at).ok()?;
    let total_bytes = match (point.uplink_bytes, point.downlink_bytes) {
        (Some(uplink), Some(downlink)) => Some(uplink.saturating_add(downlink)),
        _ => None,
    };
    Some((
        start.timestamp(),
        TrafficPointSnapshot {
            total_bytes,
            complete: point.complete,
        },
    ))
}

fn slots_by_instant(slots: &[NodeRuntimeHistorySlot]) -> BTreeMap<i64, RuntimeSlotSnapshot> {
    slots
        .iter()
        .filter_map(|slot| {
            let at = DateTime::parse_from_rfc3339(&slot.slot_start).ok()?;
            Some((
                at.timestamp(),
                RuntimeSlotSnapshot {
                    status: slot.status,
                    components: slot
                        .components
                        .iter()
                        .map(|component| (component.component.clone(), component.status))
                        .collect(),
                },
            ))
        })
        .collect()
}

fn hour_slot_starts(hour_start: DateTime<Utc>) -> [DateTime<Utc>; 2] {
    let minute = hour_start.minute();
    let minutes_to_next_slot = (30 - (minute % 30)) % 30;
    let first = hour_start + ChronoDuration::minutes(minutes_to_next_slot as i64);
    [first, first + ChronoDuration::minutes(30)]
}

fn aggregate_hour_status(
    slots: &BTreeMap<i64, RuntimeSlotSnapshot>,
    hour_start: DateTime<Utc>,
) -> PublicNodeStatus {
    let statuses = hour_slot_starts(hour_start).map(|at| {
        slots
            .get(&at.timestamp())
            .map(|slot| slot.status)
            .unwrap_or(RuntimeSummaryStatus::Unknown)
    });
    aggregate_statuses(&statuses)
}

fn aggregate_hour_components(
    slots: &BTreeMap<i64, RuntimeSlotSnapshot>,
    hour_start: DateTime<Utc>,
) -> Vec<PublicNodeComponentStatus> {
    let starts = hour_slot_starts(hour_start);
    let first = slots.get(&starts[0].timestamp());
    let second = slots.get(&starts[1].timestamp());
    let mut components = Vec::new();
    for name in PUBLIC_COMPONENT_ORDER {
        let first_status = first.and_then(|slot| slot.components.get(name)).copied();
        let second_status = second.and_then(|slot| slot.components.get(name)).copied();
        if first_status.is_none() && second_status.is_none() {
            continue;
        }
        components.push(PublicNodeComponentStatus {
            name: name.to_string(),
            status: aggregate_component_statuses(
                first_status.unwrap_or(RuntimeStatus::Unknown),
                second_status.unwrap_or(RuntimeStatus::Unknown),
            ),
        });
    }
    components
}

fn aggregate_component_statuses(first: RuntimeStatus, second: RuntimeStatus) -> PublicNodeStatus {
    let statuses = [first, second];
    let known_count = statuses
        .iter()
        .filter(|status| !matches!(status, RuntimeStatus::Unknown | RuntimeStatus::Disabled))
        .count();
    if known_count == 0 {
        return PublicNodeStatus::Unknown;
    }
    if known_count == statuses.len() && statuses.iter().all(|status| *status == RuntimeStatus::Up) {
        return PublicNodeStatus::Up;
    }
    if known_count == statuses.len() && statuses.iter().all(|status| *status == RuntimeStatus::Down)
    {
        return PublicNodeStatus::Down;
    }
    PublicNodeStatus::Degraded
}

fn aggregate_statuses(statuses: &[RuntimeSummaryStatus]) -> PublicNodeStatus {
    let known_count = statuses
        .iter()
        .filter(|status| !matches!(status, RuntimeSummaryStatus::Unknown))
        .count();
    if known_count == 0 {
        return PublicNodeStatus::Unknown;
    }
    if known_count == statuses.len()
        && statuses
            .iter()
            .all(|status| matches!(status, RuntimeSummaryStatus::Up))
    {
        return PublicNodeStatus::Up;
    }
    if known_count == statuses.len()
        && statuses
            .iter()
            .all(|status| matches!(status, RuntimeSummaryStatus::Down))
    {
        return PublicNodeStatus::Down;
    }
    PublicNodeStatus::Degraded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .expect("timestamp")
            .with_timezone(&Utc)
    }

    fn point(start: DateTime<Utc>, total: Option<u64>, complete: bool) -> TrafficSeriesPoint {
        TrafficSeriesPoint {
            start_at: rfc3339_seconds(start),
            end_at: rfc3339_seconds(start + ChronoDuration::minutes(5)),
            uplink_bytes: total,
            downlink_bytes: Some(0),
            total_bytes: total,
            complete,
            is_current_day: false,
        }
    }

    fn hour_start(now: &str) -> DateTime<Utc> {
        floor_to_five_minutes(date(now)) - ChronoDuration::hours(1)
    }

    fn slot(
        status: RuntimeSummaryStatus,
        components: &[(&str, RuntimeStatus)],
    ) -> RuntimeSlotSnapshot {
        RuntimeSlotSnapshot {
            status,
            components: components
                .iter()
                .map(|(name, status)| ((*name).to_string(), *status))
                .collect(),
        }
    }

    #[test]
    fn aggregates_runtime_status_honestly() {
        use RuntimeSummaryStatus::{Degraded as Warn, Down, Unknown, Up};

        assert_eq!(aggregate_statuses(&[Up, Up]), PublicNodeStatus::Up);
        assert_eq!(aggregate_statuses(&[Down, Down]), PublicNodeStatus::Down);
        assert_eq!(
            aggregate_statuses(&[Unknown, Unknown]),
            PublicNodeStatus::Unknown
        );
        assert_eq!(aggregate_statuses(&[Up, Down]), PublicNodeStatus::Degraded);
        assert_eq!(
            aggregate_statuses(&[Up, Unknown]),
            PublicNodeStatus::Degraded
        );
        assert_eq!(aggregate_statuses(&[Warn, Up]), PublicNodeStatus::Degraded);
        assert_eq!(
            aggregate_statuses(&[Down, Unknown]),
            PublicNodeStatus::Degraded
        );
    }

    #[test]
    fn maps_two_half_hour_slots_into_one_hour_bucket() {
        let start = hour_start("2026-12-18T12:34:00Z");
        let slots = BTreeMap::from([
            (start.timestamp(), slot(RuntimeSummaryStatus::Up, &[])),
            (
                (start + ChronoDuration::minutes(30)).timestamp(),
                slot(RuntimeSummaryStatus::Up, &[]),
            ),
        ]);
        assert_eq!(aggregate_hour_status(&slots, start), PublicNodeStatus::Up);

        let missing_second =
            BTreeMap::from([(start.timestamp(), slot(RuntimeSummaryStatus::Up, &[]))]);
        assert_eq!(
            aggregate_hour_status(&missing_second, start),
            PublicNodeStatus::Degraded
        );
    }

    #[test]
    fn aggregates_component_statuses_without_hiding_missing_slots() {
        let start = hour_start("2026-12-18T12:34:00Z");
        let slots = BTreeMap::from([
            (
                start.timestamp(),
                slot(
                    RuntimeSummaryStatus::Degraded,
                    &[
                        ("xp", RuntimeStatus::Up),
                        ("xp_proxy", RuntimeStatus::Up),
                        ("cloudflared", RuntimeStatus::Up),
                    ],
                ),
            ),
            (
                (start + ChronoDuration::minutes(30)).timestamp(),
                slot(
                    RuntimeSummaryStatus::Degraded,
                    &[
                        ("xp", RuntimeStatus::Up),
                        ("xp_proxy", RuntimeStatus::Down),
                        ("cloudflared", RuntimeStatus::Unknown),
                    ],
                ),
            ),
        ]);
        let components = aggregate_hour_components(&slots, start);
        assert_eq!(
            components
                .iter()
                .map(|component| (component.name.as_str(), component.status))
                .collect::<Vec<_>>(),
            vec![
                ("xp", PublicNodeStatus::Up),
                ("xp_proxy", PublicNodeStatus::Degraded),
                ("cloudflared", PublicNodeStatus::Degraded),
            ]
        );

        let no_component_history = BTreeMap::from([
            (start.timestamp(), slot(RuntimeSummaryStatus::Unknown, &[])),
            (
                (start + ChronoDuration::minutes(30)).timestamp(),
                slot(RuntimeSummaryStatus::Unknown, &[]),
            ),
        ]);
        assert!(aggregate_hour_components(&no_component_history, start).is_empty());
    }

    #[test]
    fn sums_cluster_traffic_and_preserves_gaps() {
        let start = hour_start("2026-12-18T12:34:00Z");
        let steps = (0..FIVE_MINUTE_BUCKETS_PER_HOUR)
            .map(|index| start + ChronoDuration::minutes((index * 5) as i64))
            .collect::<Vec<_>>();
        let complete_report = traffic_points_by_instant(TrafficReport {
            window: "24h".to_string(),
            window_start_at: rfc3339_seconds(start),
            window_end_at: rfc3339_seconds(start + ChronoDuration::hours(1)),
            timezone: "UTC".to_string(),
            summary: crate::node_history::TrafficSummary {
                mode: "unlimited".to_string(),
                cycle_start_at: None,
                cycle_end_at: None,
                uplink_bytes: 0,
                downlink_bytes: 0,
                total_bytes: 0,
                complete: true,
                tracking_since: None,
            },
            current: steps
                .iter()
                .map(|step| point(*step, Some(100), true))
                .collect(),
            reference: None,
            partial: false,
            sampling: None,
            last_sample_at: None,
            warnings: Vec::new(),
        });
        let second_report = traffic_points_by_instant(TrafficReport {
            window: "24h".to_string(),
            window_start_at: rfc3339_seconds(start),
            window_end_at: rfc3339_seconds(start + ChronoDuration::hours(1)),
            timezone: "UTC".to_string(),
            summary: crate::node_history::TrafficSummary {
                mode: "unlimited".to_string(),
                cycle_start_at: None,
                cycle_end_at: None,
                uplink_bytes: 0,
                downlink_bytes: 0,
                total_bytes: 0,
                complete: true,
                tracking_since: None,
            },
            current: steps
                .iter()
                .map(|step| point(*step, Some(50), true))
                .collect(),
            reference: None,
            partial: false,
            sampling: None,
            last_sample_at: None,
            warnings: Vec::new(),
        });

        let complete = aggregate_traffic_hours(
            &[Some(complete_report.clone()), Some(second_report.clone())],
            &[start],
        );
        assert_eq!(complete[0].total_bytes, Some(1800));
        assert!(complete[0].complete);

        let mut gapped = complete_report;
        let first_step = steps[0].timestamp();
        gapped.remove(&first_step);
        let gapped = aggregate_traffic_hours(&[Some(gapped), None], &[start]);
        assert_eq!(gapped[0].total_bytes, Some(1100));
        assert!(!gapped[0].complete);

        let empty = aggregate_traffic_hours(&[None], &[start]);
        assert_eq!(empty[0].total_bytes, None);
        assert!(!empty[0].complete);
    }
}

fn floor_to_five_minutes(at: DateTime<Utc>) -> DateTime<Utc> {
    let seconds = at.timestamp();
    let floored = seconds - seconds.rem_euclid(FIVE_MINUTE_SECONDS);
    DateTime::from_timestamp(floored, 0).unwrap_or(at)
}

fn rfc3339_seconds(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}
