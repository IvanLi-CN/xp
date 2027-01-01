use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use axum::{
    Extension, Json,
    extract::{Path, Query},
    response::{IntoResponse, Response},
};

use crate::{
    domain::Node,
    state::{DeletedEndpointRegistry, JsonSnapshotStore},
    tcp_connection_history::{ConnectionClass, Point, PointSeries, Resolution},
    tcp_connection_usage::{
        TcpConnectionEndpointView, TcpConnectionUsageEndpointOption,
        TcpConnectionUsageEndpointSeries, TcpConnectionUsageWarning, TcpConnectionUsageWindow,
        TcpConnectionUsageWindowView, build_window_view as build_tcp_connection_window_view,
    },
};

use super::tcp_connection_compact::{
    CompactEndpointSeries, CompactHistoryView, compact_endpoint_series, compact_history,
    step_seconds as compact_step_seconds,
};
use super::tcp_connection_peer::{forward_peer_payload, peer_local_query};
use super::{ApiError, AppState, InternalSignatureAuth, mesh, send_mesh_internal_read};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryWindow {
    Hours24,
    Days7,
    Days30,
    Days90,
}

impl HistoryWindow {
    pub(super) fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.unwrap_or("24h") {
            "24h" => Ok(Self::Hours24),
            "7d" => Ok(Self::Days7),
            "30d" => Ok(Self::Days30),
            "90d" => Ok(Self::Days90),
            _ => Err("invalid window, expected 24h, 7d, 30d or 90d"),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::Days90 => "90d",
        }
    }

    pub(super) fn duration(self) -> Duration {
        match self {
            Self::Hours24 => Duration::hours(24),
            Self::Days7 => Duration::days(7),
            Self::Days30 => Duration::days(30),
            Self::Days90 => Duration::days(90),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestedResolution {
    Auto,
    Minute,
    FiveMinute,
    Daily,
}

impl RequestedResolution {
    pub(super) fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.unwrap_or("auto") {
            "auto" => Ok(Self::Auto),
            "1m" => Ok(Self::Minute),
            "5m" => Ok(Self::FiveMinute),
            "daily" => Ok(Self::Daily),
            _ => Err("invalid resolution, expected auto, 1m, 5m or daily"),
        }
    }

    pub(super) fn resolve(self, window: HistoryWindow) -> Option<Resolution> {
        match (self, window) {
            (Self::Minute, HistoryWindow::Hours24) => None,
            (Self::Minute, _) => Some(Resolution::FiveMinute),
            (Self::FiveMinute, HistoryWindow::Hours24) => Some(Resolution::FiveMinute),
            (Self::FiveMinute, _) => Some(Resolution::FiveMinute),
            (Self::Daily, _) => Some(Resolution::Daily),
            (Self::Auto, HistoryWindow::Hours24) => None,
            (Self::Auto, HistoryWindow::Days7) => Some(Resolution::FiveMinute),
            (Self::Auto, HistoryWindow::Days30 | HistoryWindow::Days90) => Some(Resolution::Daily),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SeriesPoint {
    pub(super) bucket_start: String,
    pub(super) min: u32,
    pub(super) avg: f64,
    pub(super) max: u32,
    pub(super) samples_expected: u32,
    pub(super) samples_actual: u32,
    pub(super) truncated: bool,
    pub(super) partial: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SeriesView {
    pub(super) approximate: bool,
    pub(super) points: Vec<SeriesPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ClassSeriesView {
    pub(super) class: String,
    pub(super) approximate: bool,
    pub(super) points: Vec<SeriesPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SubjectSeriesView {
    pub(super) class: String,
    pub(super) subject: String,
    pub(super) approximate: bool,
    pub(super) points: Vec<SeriesPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct DeletedSubject {
    pub(super) class: String,
    pub(super) subject: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct GapView {
    pub(super) start: String,
    pub(super) end: String,
    pub(super) reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PartialBucket {
    pub(super) bucket_start: String,
    pub(super) reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ConnectionHistoryView {
    pub(super) window: String,
    pub(super) window_start: String,
    pub(super) window_end: String,
    pub(super) resolution: String,
    pub(super) quality: String,
    pub(super) reasons: Vec<String>,
    pub(super) truncated: bool,
    pub(super) truncated_buckets: Vec<String>,
    pub(super) partial_buckets: Vec<PartialBucket>,
    pub(super) deleted_subjects: Vec<DeletedSubject>,
    pub(super) subjects_truncated: bool,
    pub(super) subjects_omitted: bool,
    pub(super) subjects_next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) watermark: Option<String>,
    pub(super) gaps: Vec<GapView>,
    pub(super) total: SeriesView,
    pub(super) classes: Vec<ClassSeriesView>,
    pub(super) subjects: Vec<SubjectSeriesView>,
}

fn point_view(point: &Point) -> SeriesPoint {
    SeriesPoint {
        bucket_start: point.bucket_start.to_rfc3339(),
        min: point.min,
        avg: point.avg,
        max: point.max,
        samples_expected: point.samples_expected,
        samples_actual: point.samples_actual,
        truncated: point.truncated,
        partial: point.partial,
    }
}

fn class_approximate(resolution: Option<Resolution>) -> bool {
    // Daily class extrema come from per-subject extrema; raw and 5m class sums are exact.
    resolution == Some(Resolution::Daily)
}

pub(super) struct HistoryRequest<'a> {
    pub(super) series: &'a PointSeries,
    pub(super) window: HistoryWindow,
    pub(super) resolution: Option<Resolution>,
    pub(super) deleted: &'a DeletedEndpointRegistry,
    pub(super) node_id: &'a str,
    pub(super) endpoint_filter: &'a [String],
    pub(super) subjects_limit: usize,
    pub(super) reasons: Vec<String>,
    pub(super) gaps: Vec<GapView>,
    pub(super) now: DateTime<Utc>,
}

pub(super) struct SnapshotSeries {
    pub(super) class: String,
    pub(super) approximate: bool,
    pub(super) points: Vec<Point>,
}

pub(super) struct SnapshotSubject {
    pub(super) class: String,
    pub(super) subject: String,
    pub(super) points: Vec<Point>,
}

pub(super) struct HistorySnapshot {
    pub(super) window: String,
    pub(super) resolution: String,
    pub(super) window_start: DateTime<Utc>,
    pub(super) window_end: DateTime<Utc>,
    pub(super) quality: String,
    pub(super) reasons: Vec<String>,
    pub(super) gaps: Vec<GapView>,
    pub(super) deleted_subjects: Vec<DeletedSubject>,
    pub(super) subjects_truncated: bool,
    pub(super) subjects_omitted: bool,
    pub(super) watermark: Option<String>,
    pub(super) total: Vec<Point>,
    pub(super) classes: Vec<SnapshotSeries>,
    pub(super) subjects: Vec<SnapshotSubject>,
}

fn coverage_expected(point: &Point, resolution: Option<Resolution>, now: DateTime<Utc>) -> u32 {
    let Some(resolution) = resolution else {
        return point.samples_expected;
    };
    let bucket_start = crate::tcp_connection_history::floor_bucket(point.bucket_start, resolution);
    let bucket_end = bucket_start + Duration::minutes(resolution.minutes());
    if now >= bucket_end {
        return point.samples_expected;
    }
    if now <= bucket_start {
        return 0;
    }
    let elapsed = (now - bucket_start).num_minutes();
    u32::try_from(elapsed.clamp(0, i64::from(point.samples_expected)))
        .unwrap_or(point.samples_expected)
}

fn trailing_incomplete(
    series: &PointSeries,
    resolution: Option<Resolution>,
    now: DateTime<Utc>,
) -> bool {
    let Some(last) = series.total.last() else {
        return true;
    };
    let last_complete = match resolution {
        None => now - Duration::minutes(1),
        Some(resolution) => {
            let bucket = crate::tcp_connection_history::floor_bucket(now, resolution);
            if bucket + Duration::minutes(resolution.minutes()) <= now {
                bucket
            } else {
                bucket - Duration::minutes(resolution.minutes())
            }
        }
    };
    match resolution {
        None => crate::tcp_connection_history::floor_minute(last.bucket_start) < last_complete,
        Some(resolution) => {
            crate::tcp_connection_history::floor_bucket(last.bucket_start, resolution)
                < last_complete
        }
    }
}

/// Shared semantic model of one response. Both the legacy point shape and the compact columnar
/// shape serialize this same snapshot, so they cannot drift apart.
pub(super) fn build_history_snapshot(request: HistoryRequest<'_>) -> HistorySnapshot {
    let HistoryRequest {
        series,
        window,
        resolution,
        deleted,
        node_id,
        endpoint_filter,
        subjects_limit,
        reasons,
        gaps,
        now,
    } = request;
    let now = crate::tcp_connection_history::floor_minute(now);
    let deleted_subjects = deleted
        .iter()
        .filter(|(_, record)| record.node_id == node_id)
        .map(|(endpoint_id, _)| DeletedSubject {
            class: ConnectionClass::Inbound.as_str().to_string(),
            subject: endpoint_id.clone(),
        })
        .collect::<Vec<_>>();

    let filter = endpoint_filter
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let matches_filter = |subject: &str| filter.is_empty() || filter.contains(&subject);
    let blocked = deleted_by_class(deleted, node_id);

    let classes = series
        .classes
        .iter()
        .map(|(class, points)| SnapshotSeries {
            class: class.as_str().to_string(),
            approximate: class_approximate(resolution),
            points: points.clone(),
        })
        .collect::<Vec<_>>();

    let mut subjects = Vec::new();
    for ((class, subject), points) in &series.subjects {
        if blocked
            .get(class)
            .is_some_and(|removed| removed.iter().any(|item| item == subject))
        {
            continue;
        }
        if *class == ConnectionClass::Inbound && !matches_filter(subject) {
            continue;
        }
        subjects.push(SnapshotSubject {
            class: class.as_str().to_string(),
            subject: subject.clone(),
            points: points.clone(),
        });
    }
    let subjects_truncated = subjects.len() > subjects_limit;
    subjects.truncate(subjects_limit);

    let mut reasons = reasons;
    if !deleted_subjects.is_empty() && !reasons.iter().any(|item| item == "endpoint_deleted") {
        reasons.push("endpoint_deleted".to_string());
    }
    let truncated = series.total.iter().any(|point| point.truncated);
    let partial = series.total.iter().any(|point| point.partial);
    let expected_start = now - window.duration() + Duration::minutes(1);
    let leading_incomplete = match series.total.first() {
        None => true,
        Some(first) => match resolution {
            None => {
                crate::tcp_connection_history::floor_minute(first.bucket_start) > expected_start
            }
            Some(resolution) => {
                crate::tcp_connection_history::floor_bucket(first.bucket_start, resolution)
                    > crate::tcp_connection_history::floor_bucket(expected_start, resolution)
            }
        },
    };
    let coverage_incomplete = leading_incomplete
        || trailing_incomplete(series, resolution, now)
        || series
            .total
            .iter()
            .any(|point| point.samples_actual < coverage_expected(point, resolution, now));
    let quality = if reasons.iter().any(|item| item == "unsupported") {
        "unsupported"
    } else if truncated
        || partial
        || coverage_incomplete
        || !gaps.is_empty()
        || series.total.is_empty()
        || reasons.iter().any(|item| {
            matches!(
                item.as_str(),
                "target_node_unsupported" | "target_node_unreachable" | "legacy_inbound_only"
            )
        })
    {
        "partial"
    } else {
        "complete"
    };

    let watermark = series
        .total
        .last()
        .map(|point| point.bucket_start.to_rfc3339());
    let window_start = series
        .total
        .first()
        .map(|point| point.bucket_start)
        .unwrap_or_else(|| now - window.duration() + Duration::minutes(1));
    let window_end = series
        .total
        .last()
        .map(|point| point.bucket_start)
        .unwrap_or(now);

    HistorySnapshot {
        window: window.as_str().to_string(),
        resolution: resolution
            .map(|value| value.as_str().to_string())
            .unwrap_or_else(|| "1m".to_string()),
        window_start,
        window_end,
        quality: quality.to_string(),
        reasons,
        gaps,
        deleted_subjects,
        subjects_truncated,
        subjects_omitted: false,
        watermark,
        total: series.total.clone(),
        classes,
        subjects,
    }
}

/// Legacy response shape. Byte-for-byte identical to the pre-compact contract.
pub(super) fn legacy_view(snapshot: &HistorySnapshot) -> ConnectionHistoryView {
    let total_points = snapshot.total.iter().map(point_view).collect::<Vec<_>>();
    let truncated_buckets = total_points
        .iter()
        .filter(|point| point.truncated)
        .map(|point| point.bucket_start.clone())
        .collect::<Vec<_>>();
    let partial_buckets = total_points
        .iter()
        .filter(|point| point.partial)
        .map(|point| PartialBucket {
            bucket_start: point.bucket_start.clone(),
            reason: "partial_read".to_string(),
        })
        .collect::<Vec<_>>();
    ConnectionHistoryView {
        window: snapshot.window.clone(),
        window_start: snapshot
            .window_start
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        window_end: snapshot
            .window_end
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        resolution: snapshot.resolution.clone(),
        quality: snapshot.quality.clone(),
        reasons: snapshot.reasons.clone(),
        truncated: !truncated_buckets.is_empty(),
        truncated_buckets,
        partial_buckets,
        deleted_subjects: snapshot.deleted_subjects.clone(),
        subjects_truncated: snapshot.subjects_truncated,
        subjects_omitted: snapshot.subjects_omitted,
        subjects_next_cursor: None,
        watermark: snapshot.watermark.clone(),
        gaps: snapshot.gaps.clone(),
        total: SeriesView {
            approximate: false,
            points: total_points,
        },
        classes: snapshot
            .classes
            .iter()
            .map(|series| ClassSeriesView {
                class: series.class.clone(),
                approximate: series.approximate,
                points: series.points.iter().map(point_view).collect(),
            })
            .collect(),
        subjects: snapshot
            .subjects
            .iter()
            .map(|series| SubjectSeriesView {
                class: series.class.clone(),
                subject: series.subject.clone(),
                approximate: false,
                points: series.points.iter().map(point_view).collect(),
            })
            .collect(),
    }
}

fn deleted_by_class(
    registry: &DeletedEndpointRegistry,
    node_id: &str,
) -> BTreeMap<ConnectionClass, Vec<String>> {
    let mut deleted = BTreeMap::new();
    for (endpoint_id, record) in registry {
        if record.node_id == node_id {
            deleted
                .entry(ConnectionClass::Inbound)
                .or_insert_with(Vec::new)
                .push(endpoint_id.clone());
        }
    }
    deleted
}

pub(super) fn class_filter(series: &PointSeries, classes: &[String]) -> PointSeries {
    if classes.is_empty() {
        return series.clone();
    }
    let mut filtered = PointSeries {
        total: series.total.clone(),
        classes: BTreeMap::new(),
        subjects: BTreeMap::new(),
    };
    for (class, points) in &series.classes {
        if classes.iter().any(|item| item == class.as_str()) {
            filtered.classes.insert(*class, points.clone());
        }
    }
    for ((class, subject), points) in &series.subjects {
        if classes.iter().any(|item| item == class.as_str()) {
            filtered
                .subjects
                .insert((*class, subject.clone()), points.clone());
        }
    }
    filtered
}

/// Local history for 24h/1m and 7d/5m. The legacy report keeps the old field shapes.
pub(super) struct LocalHistoryRequest<'a> {
    pub(super) data_dir: &'a std::path::Path,
    pub(super) node_id: &'a str,
    pub(super) window: HistoryWindow,
    pub(super) resolution: RequestedResolution,
    pub(super) classes: &'a [String],
    pub(super) endpoint_filter: &'a [String],
    pub(super) subjects_limit: usize,
    pub(super) deleted: &'a DeletedEndpointRegistry,
}

pub(super) fn build_local_tcp_history(request: LocalHistoryRequest<'_>) -> HistorySnapshot {
    let LocalHistoryRequest {
        data_dir,
        node_id,
        window,
        resolution,
        classes,
        endpoint_filter,
        subjects_limit,
        deleted,
    } = request;
    let resolved = resolution.resolve(window);
    let now = crate::tcp_connection_history::floor_minute(Utc::now());
    let series = match crate::tcp_connection_history::local_series(
        data_dir,
        node_id,
        window.duration(),
        resolved,
        now,
    ) {
        Ok(series) => series,
        Err(err) => {
            tracing::warn!(%err, "failed to read local tcp connection history");
            crate::tcp_connection_history::PointSeries::default()
        }
    };
    let series = class_filter(&series, classes);
    let gaps = super::tcp_connection_gaps::local_gaps(&series, resolved);
    build_history_snapshot(HistoryRequest {
        series: &series,
        window,
        resolution: resolved,
        deleted,
        node_id,
        endpoint_filter,
        subjects_limit,
        reasons: Vec::new(),
        gaps,
        now,
    })
}

pub(super) fn build_tcp_connection_endpoint_views(
    store: &JsonSnapshotStore,
    node_id: &str,
) -> Vec<TcpConnectionEndpointView> {
    let mut endpoints = store
        .list_endpoints()
        .into_iter()
        // Deleted endpoints must disappear from the legacy fields too, not only from subjects.
        .filter(|endpoint| {
            endpoint.node_id == node_id
                && !store
                    .state()
                    .deleted_endpoints
                    .contains_key(&endpoint.endpoint_id)
        })
        .map(|endpoint| TcpConnectionEndpointView {
            node_id: endpoint.node_id,
            endpoint_id: endpoint.endpoint_id,
            endpoint_tag: endpoint.tag,
            port: endpoint.port,
        })
        .collect::<Vec<_>>();
    endpoints.sort_by(|left, right| {
        left.endpoint_tag
            .cmp(&right.endpoint_tag)
            .then_with(|| left.port.cmp(&right.port))
            .then_with(|| left.endpoint_id.cmp(&right.endpoint_id))
    });
    endpoints
}

pub(super) fn build_local_node_tcp_connections_report(
    store: &JsonSnapshotStore,
    node_id: &str,
    window: TcpConnectionUsageWindow,
) -> TcpConnectionUsageWindowView {
    let endpoints = build_tcp_connection_endpoint_views(store, node_id);
    let mut report = build_tcp_connection_window_view(
        store.tcp_connection_usage(),
        Utc::now(),
        window,
        &endpoints,
    );
    // The registry is authoritative for endpoint visibility across every response field.
    let allowed = endpoints
        .iter()
        .map(|endpoint| endpoint.endpoint_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    report
        .per_endpoint_series
        .retain(|series| allowed.contains(series.endpoint_id.as_str()));
    report
}

pub(super) fn admin_tcp_response(
    node: Node,
    report: TcpConnectionUsageWindowView,
    snapshot: HistorySnapshot,
    compact: bool,
) -> Response {
    if compact {
        let step_seconds = compact_step_seconds(&snapshot.resolution);
        let per_endpoint_series = compact_endpoint_series(
            &report.per_endpoint_series,
            snapshot.window_start,
            snapshot.window_end,
            step_seconds,
        );
        let history = compact_history(&snapshot, step_seconds);
        Json(AdminNodeTcpConnectionsCompactResponse {
            node,
            warnings: report.warnings,
            endpoints: report.endpoints,
            per_endpoint_series,
            history,
        })
        .into_response()
    } else {
        let history = legacy_view(&snapshot);
        Json(AdminNodeTcpConnectionsResponse {
            node,
            warnings: report.warnings,
            endpoints: report.endpoints,
            per_endpoint_series: report.per_endpoint_series,
            history,
        })
        .into_response()
    }
}

pub(super) async fn admin_internal_get_local_node_tcp_connections(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Query(query): Query<TcpConnectionUsageQuery>,
) -> Result<Response, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let window =
        HistoryWindow::parse(query.window.as_deref()).map_err(ApiError::invalid_request)?;
    let resolution = RequestedResolution::parse(query.resolution.as_deref())
        .map_err(ApiError::invalid_request)?;
    validate_connection_classes(&query.class)?;
    let subjects_limit = query.subjects_limit.unwrap_or(20).min(100);
    let compact = parse_series(query.series.as_deref())?;
    let node = {
        let store = state.store.lock().await;
        store.get_node(&state.cluster.node_id).ok_or_else(|| {
            ApiError::not_found(format!("node not found: {}", state.cluster.node_id))
        })?
    };
    let legacy_window = legacy_tcp_window(window, query.window.as_deref())?;
    let (report, snapshot) = load_local_tcp_connections(
        &state,
        &node.node_id,
        window,
        legacy_window,
        resolution,
        &query,
        subjects_limit,
    )
    .await?;
    Ok(admin_tcp_response(node, report, snapshot, compact))
}

async fn load_local_tcp_connections(
    state: &AppState,
    node_id: &str,
    window: HistoryWindow,
    legacy_window: Option<TcpConnectionUsageWindow>,
    resolution: RequestedResolution,
    query: &TcpConnectionUsageQuery,
    subjects_limit: usize,
) -> Result<(TcpConnectionUsageWindowView, HistorySnapshot), ApiError> {
    let (report, deleted) = {
        let store = state.store.lock().await;
        let report = match legacy_window {
            Some(legacy) => build_local_node_tcp_connections_report(&store, node_id, legacy),
            None => {
                let deleted = &store.state().deleted_endpoints;
                let endpoints = build_tcp_connection_endpoint_views(&store, node_id)
                    .into_iter()
                    .filter(|endpoint| !deleted.contains_key(&endpoint.endpoint_id))
                    .map(|endpoint| TcpConnectionUsageEndpointOption {
                        endpoint_id: endpoint.endpoint_id,
                        endpoint_tag: endpoint.endpoint_tag,
                        port: endpoint.port,
                    })
                    .collect();
                TcpConnectionUsageWindowView {
                    warnings: Vec::new(),
                    endpoints,
                    per_endpoint_series: Vec::new(),
                }
            }
        };
        (report, store.state().deleted_endpoints.clone())
    };
    let data_dir = state.config.data_dir.clone();
    let node_id = node_id.to_owned();
    let classes = query.class.clone();
    let endpoint_filter = query.endpoint_id.clone();
    let snapshot = tokio::task::spawn_blocking(move || {
        build_local_tcp_history(LocalHistoryRequest {
            data_dir: &data_dir,
            node_id: &node_id,
            window,
            resolution,
            classes: &classes,
            endpoint_filter: &endpoint_filter,
            subjects_limit,
            deleted: &deleted,
        })
    })
    .await
    .map_err(|err| {
        tracing::warn!(%err, "local tcp connection history task failed");
        ApiError::internal("local tcp connection history task failed")
    })?;
    Ok((report, snapshot))
}

fn legacy_tcp_window(
    window: HistoryWindow,
    raw: Option<&str>,
) -> Result<Option<TcpConnectionUsageWindow>, ApiError> {
    match window {
        HistoryWindow::Hours24 | HistoryWindow::Days7 => TcpConnectionUsageWindow::parse(raw)
            .map(Some)
            .map_err(ApiError::invalid_request),
        HistoryWindow::Days30 | HistoryWindow::Days90 => Ok(None),
    }
}

pub(super) async fn admin_get_node_tcp_connections(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<TcpConnectionUsageQuery>,
) -> Result<Response, ApiError> {
    let window =
        HistoryWindow::parse(query.window.as_deref()).map_err(ApiError::invalid_request)?;
    let resolution = RequestedResolution::parse(query.resolution.as_deref())
        .map_err(ApiError::invalid_request)?;
    validate_connection_classes(&query.class)?;
    let subjects_limit = query.subjects_limit.unwrap_or(20).min(100);
    let compact = parse_series(query.series.as_deref())?;
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };

    let legacy_window = legacy_tcp_window(window, query.window.as_deref())?;
    if node.node_id == state.cluster.node_id {
        let (report, snapshot) = load_local_tcp_connections(
            &state,
            &node.node_id,
            window,
            legacy_window,
            resolution,
            &query,
            subjects_limit,
        )
        .await?;
        return Ok(admin_tcp_response(node, report, snapshot, compact));
    }

    let base = node.api_base_url.trim_end_matches('/');
    if base.is_empty() {
        return Ok(empty_remote_tcp_response(
            &state,
            node,
            window,
            resolution,
            &query,
            "target_node_unreachable",
        )
        .await);
    }

    let client = state.mesh_client.clone();
    let response = match send_mesh_internal_read(
        &state,
        &client,
        &node,
        peer_local_query(window, &query, subjects_limit, compact),
        mesh::PEER_READ_FIRST_BYTE_BUDGET,
    )
    .await
    {
        Ok(response) => response,
        Err(_) => {
            return Ok(empty_remote_tcp_response(
                &state,
                node,
                window,
                resolution,
                &query,
                "target_node_unreachable",
            )
            .await);
        }
    };

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // An older target node has no new history fields; degrade instead of fabricating them.
        let (report, snapshot) = {
            let store = state.store.lock().await;
            let report = TcpConnectionUsageWindowView {
                warnings: Vec::new(),
                endpoints: Vec::new(),
                per_endpoint_series: Vec::new(),
            };
            let snapshot = build_history_snapshot(HistoryRequest {
                series: &crate::tcp_connection_history::PointSeries::default(),
                window,
                resolution: resolution.resolve(window),
                deleted: &store.state().deleted_endpoints,
                node_id: &node.node_id,
                endpoint_filter: &query.endpoint_id,
                subjects_limit,
                reasons: vec![
                    "target_node_unsupported".to_string(),
                    "unsupported".to_string(),
                ],
                gaps: Vec::new(),
                now: crate::tcp_connection_history::floor_minute(Utc::now()),
            });
            (report, snapshot)
        };
        // The local fallback must not claim a shape the target could not produce.
        return Ok(admin_tcp_response(node, report, snapshot, false));
    }

    if !response.status().is_success() {
        return Err(ApiError::internal(format!(
            "node tcp connections request failed: {}",
            response.status()
        )));
    }

    // The target already applied every filter and picked its own shape, so forward the payload
    // untouched instead of decoding and re-serializing up to two megabytes.
    forward_peer_payload(response)
}

async fn empty_remote_tcp_response(
    state: &AppState,
    node: Node,
    window: HistoryWindow,
    resolution: RequestedResolution,
    query: &TcpConnectionUsageQuery,
    reason: &str,
) -> Response {
    let subjects_limit = query.subjects_limit.unwrap_or(20).min(100);
    let compact = matches!(query.series.as_deref(), Some("compact"));
    let (report, snapshot) = {
        let store = state.store.lock().await;
        let report = TcpConnectionUsageWindowView {
            warnings: Vec::new(),
            endpoints: Vec::new(),
            per_endpoint_series: Vec::new(),
        };
        let snapshot = build_history_snapshot(HistoryRequest {
            series: &crate::tcp_connection_history::PointSeries::default(),
            window,
            resolution: resolution.resolve(window),
            deleted: &store.state().deleted_endpoints,
            node_id: &node.node_id,
            endpoint_filter: &query.endpoint_id,
            subjects_limit,
            reasons: vec![reason.to_string()],
            gaps: Vec::new(),
            now: crate::tcp_connection_history::floor_minute(Utc::now()),
        });
        (report, snapshot)
    };
    admin_tcp_response(node, report, snapshot, compact)
}

pub(super) fn validate_connection_classes(classes: &[String]) -> Result<(), ApiError> {
    for class in classes {
        if crate::tcp_connection_history::ConnectionClass::parse(class).is_none() {
            return Err(ApiError::invalid_request(format!(
                "invalid connection class: {class}"
            )));
        }
    }
    Ok(())
}

/// `series` is a closed set: the compact projection or the default legacy shape.
pub(super) fn parse_series(raw: Option<&str>) -> Result<bool, ApiError> {
    match raw {
        None => Ok(false),
        Some("compact") => Ok(true),
        Some(other) => Err(ApiError::invalid_request(format!(
            "invalid series, expected compact: {other}"
        ))),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct TcpConnectionUsageQuery {
    pub(super) window: Option<String>,
    pub(super) resolution: Option<String>,
    #[serde(default)]
    pub(super) class: Vec<String>,
    #[serde(default)]
    pub(super) endpoint_id: Vec<String>,
    pub(super) subjects_limit: Option<usize>,
    pub(super) series: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct AdminNodeTcpConnectionsResponse {
    node: Node,
    warnings: Vec<TcpConnectionUsageWarning>,
    endpoints: Vec<TcpConnectionUsageEndpointOption>,
    per_endpoint_series: Vec<TcpConnectionUsageEndpointSeries>,
    #[serde(flatten)]
    history: ConnectionHistoryView,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct AdminNodeTcpConnectionsCompactResponse {
    node: Node,
    warnings: Vec<TcpConnectionUsageWarning>,
    endpoints: Vec<TcpConnectionUsageEndpointOption>,
    per_endpoint_series: Vec<CompactEndpointSeries>,
    #[serde(flatten)]
    history: CompactHistoryView,
}
