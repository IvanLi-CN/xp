use axum::response::Response;

use super::*;

pub(super) async fn maybe_prometheus_response(
    state: &AppState,
    node: &Node,
    window: HistoryWindow,
    resolution: RequestedResolution,
    query: &TcpConnectionUsageQuery,
    subjects_limit: usize,
    compact: bool,
) -> Result<Option<Response>, ApiError> {
    let Some(client) = crate::http::prometheus_history::client(state) else {
        return Ok(None);
    };
    let mut snapshot = crate::http::prometheus_history::tcp_connection_history(
        client,
        &state.cluster.cluster_id,
        &node.node_id,
        window,
        resolution,
        &query.class,
    )
    .await?;
    let remote_short = !window.is_long_term() && node.node_id != state.cluster.node_id;
    let (legacy_report, legacy_snapshot) = if window.is_long_term() {
        load_repository_tcp_connections(
            state,
            node,
            window,
            resolution,
            RepositoryHistoryParams {
                classes: &query.class,
                endpoint_filter: &query.endpoint_id,
                subjects_limit,
                compact,
            },
        )
        .await?
    } else if !remote_short {
        let legacy_window = TcpConnectionUsageWindow::parse(query.window.as_deref())
            .map_err(ApiError::invalid_request)?;
        let (report, deleted) = {
            let store = state.store.lock().await;
            let report =
                build_local_node_tcp_connections_report(&store, &node.node_id, legacy_window);
            (report, store.state().deleted_endpoints.clone())
        };
        let data_dir = state.config.data_dir.clone();
        let node_id = node.node_id.clone();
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
        .map_err(|error| ApiError::internal(format!("tcp history task failed: {error}")))?;
        (report, snapshot)
    } else {
        match remote_short_legacy(state, node, window, query, subjects_limit).await {
            Some(legacy) => legacy,
            None => empty_remote_legacy(&snapshot),
        }
    };
    let window_start = snapshot.window_start;
    let window_end = snapshot.window_end;
    let deleted_subjects = legacy_snapshot
        .deleted_subjects
        .iter()
        .map(|subject| (subject.class.clone(), subject.subject.clone()))
        .collect::<std::collections::BTreeSet<_>>();
    snapshot.deleted_subjects = legacy_snapshot.deleted_subjects;
    snapshot.subjects = legacy_snapshot
        .subjects
        .into_iter()
        .filter_map(|mut subject| {
            if deleted_subjects.contains(&(subject.class.clone(), subject.subject.clone())) {
                return None;
            }
            subject.points.retain(|point| {
                point.bucket_start >= window_start && point.bucket_start <= window_end
            });
            (!subject.points.is_empty()).then_some(subject)
        })
        .collect();
    snapshot.subjects_truncated = legacy_snapshot.subjects_truncated;
    snapshot.subjects_omitted = legacy_snapshot.subjects_omitted;
    if window.is_long_term() || remote_short {
        for reason in legacy_snapshot.reasons {
            if !snapshot.reasons.contains(&reason) {
                snapshot.reasons.push(reason);
            }
        }
        snapshot.gaps.extend(
            legacy_snapshot
                .gaps
                .into_iter()
                .filter_map(|gap| clip_gap(gap, window_start, window_end)),
        );
        if legacy_snapshot.quality == "unsupported" {
            snapshot.quality = "unsupported".to_string();
        } else if legacy_snapshot.quality != "complete" && snapshot.quality == "complete" {
            snapshot.quality = "partial".to_string();
        }
    }
    if !snapshot.deleted_subjects.is_empty()
        && !snapshot
            .reasons
            .iter()
            .any(|reason| reason == "endpoint_deleted")
    {
        snapshot.reasons.push("endpoint_deleted".to_string());
    }
    let window_end_exclusive =
        window_end + Duration::seconds(i64::from(compact_step_seconds(&snapshot.resolution)));
    let report = TcpConnectionUsageWindowView {
        window_start: snapshot.window_start.to_rfc3339(),
        window_end: snapshot.window_end.to_rfc3339(),
        warnings: legacy_report.warnings,
        endpoints: legacy_report.endpoints,
        per_endpoint_series: legacy_report
            .per_endpoint_series
            .into_iter()
            .map(|mut series| {
                series.series.retain(|point| {
                    DateTime::parse_from_rfc3339(&point.minute)
                        .map(|value| value.with_timezone(&Utc))
                        .is_ok_and(|minute| minute >= window_start && minute < window_end_exclusive)
                });
                series
            })
            .collect(),
    };
    Ok(Some(admin_tcp_response(
        node.clone(),
        report,
        snapshot,
        compact,
    )))
}

async fn remote_short_legacy(
    state: &AppState,
    node: &Node,
    window: HistoryWindow,
    query: &TcpConnectionUsageQuery,
    subjects_limit: usize,
) -> Option<(TcpConnectionUsageWindowView, HistorySnapshot)> {
    let client = state.mesh_client.clone();
    let response = send_mesh_internal_read(
        state,
        &client,
        node,
        peer_local_query(window, query, subjects_limit, false),
        mesh::PEER_READ_FIRST_BYTE_BUDGET,
    )
    .await
    .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload = response
        .json::<AdminNodeTcpConnectionsResponse>()
        .await
        .ok()?;
    let report = TcpConnectionUsageWindowView {
        window_start: payload.history.window_start.clone(),
        window_end: payload.history.window_end.clone(),
        warnings: payload.warnings,
        endpoints: payload.endpoints,
        per_endpoint_series: payload.per_endpoint_series,
    };
    let snapshot = snapshot_from_legacy_view(payload.history)?;
    Some((report, snapshot))
}

fn empty_remote_legacy(
    snapshot: &HistorySnapshot,
) -> (TcpConnectionUsageWindowView, HistorySnapshot) {
    let window_start = snapshot.window_start.to_rfc3339();
    let window_end = snapshot.window_end.to_rfc3339();
    let legacy_snapshot = HistorySnapshot {
        window: snapshot.window.clone(),
        resolution: snapshot.resolution.clone(),
        window_start: snapshot.window_start,
        window_end: snapshot.window_end,
        quality: "partial".to_string(),
        reasons: vec!["target_node_unreachable".to_string()],
        gaps: Vec::new(),
        deleted_subjects: Vec::new(),
        subjects_truncated: false,
        subjects_omitted: true,
        watermark: None,
        total: Vec::new(),
        classes: Vec::new(),
        subjects: Vec::new(),
    };
    let report = TcpConnectionUsageWindowView {
        window_start,
        window_end,
        warnings: Vec::new(),
        endpoints: Vec::new(),
        per_endpoint_series: Vec::new(),
    };
    (report, legacy_snapshot)
}

fn snapshot_from_legacy_view(view: ConnectionHistoryView) -> Option<HistorySnapshot> {
    let window_start = DateTime::parse_from_rfc3339(&view.window_start)
        .ok()?
        .with_timezone(&Utc);
    let window_end = DateTime::parse_from_rfc3339(&view.window_end)
        .ok()?
        .with_timezone(&Utc);
    Some(HistorySnapshot {
        window: view.window,
        resolution: view.resolution,
        window_start,
        window_end,
        quality: view.quality,
        reasons: view.reasons,
        gaps: view.gaps,
        deleted_subjects: view.deleted_subjects,
        subjects_truncated: view.subjects_truncated,
        subjects_omitted: view.subjects_omitted,
        watermark: view.watermark,
        total: view
            .total
            .points
            .into_iter()
            .filter_map(point_from_view)
            .collect(),
        classes: view
            .classes
            .into_iter()
            .map(|series| SnapshotSeries {
                class: series.class,
                approximate: series.approximate,
                points: series
                    .points
                    .into_iter()
                    .filter_map(point_from_view)
                    .collect(),
            })
            .collect(),
        subjects: view
            .subjects
            .into_iter()
            .map(|series| SnapshotSubject {
                class: series.class,
                subject: series.subject,
                points: series
                    .points
                    .into_iter()
                    .filter_map(point_from_view)
                    .collect(),
            })
            .collect(),
    })
}

fn point_from_view(point: SeriesPoint) -> Option<Point> {
    Some(Point {
        bucket_start: DateTime::parse_from_rfc3339(&point.bucket_start)
            .ok()?
            .with_timezone(&Utc),
        min: point.min,
        avg: point.avg,
        max: point.max,
        samples_expected: point.samples_expected,
        samples_actual: point.samples_actual,
        truncated: point.truncated,
        partial: point.partial,
    })
}

fn clip_gap(
    gap: GapView,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Option<GapView> {
    let start = DateTime::parse_from_rfc3339(&gap.start)
        .ok()?
        .with_timezone(&Utc);
    let end = DateTime::parse_from_rfc3339(&gap.end)
        .ok()?
        .with_timezone(&Utc);
    let start = start.max(window_start);
    let end = end.min(window_end);
    if start > end {
        return None;
    }
    Some(GapView {
        start: start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        end: end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        reason: gap.reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_gap_intersects_window() {
        let window_start = DateTime::from_timestamp(1_000, 0).unwrap();
        let window_end = DateTime::from_timestamp(2_000, 0).unwrap();
        let clipped = clip_gap(
            GapView {
                start: "1970-01-01T00:08:20Z".to_string(),
                end: "1970-01-01T00:25:00Z".to_string(),
                reason: "repository_gap".to_string(),
            },
            window_start,
            window_end,
        )
        .expect("overlapping gap");
        assert_eq!(clipped.start, "1970-01-01T00:16:40Z");
        assert_eq!(clipped.end, "1970-01-01T00:25:00Z");
        assert!(
            clip_gap(
                GapView {
                    start: "1970-01-01T00:41:40Z".to_string(),
                    end: "1970-01-01T00:50:00Z".to_string(),
                    reason: "repository_gap".to_string(),
                },
                window_start,
                window_end,
            )
            .is_none()
        );
    }
}
