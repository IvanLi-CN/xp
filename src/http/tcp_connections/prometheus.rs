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
    if !(window.is_long_term() || node.node_id == state.cluster.node_id) {
        return Ok(None);
    }
    let mut snapshot = crate::http::prometheus_history::tcp_connection_history(
        client,
        &state.cluster.cluster_id,
        &node.node_id,
        window,
        resolution,
        &query.class,
    )
    .await?;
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
    } else {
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
    };
    snapshot.deleted_subjects = legacy_snapshot.deleted_subjects;
    snapshot.subjects = legacy_snapshot.subjects;
    snapshot.subjects_truncated = legacy_snapshot.subjects_truncated;
    snapshot.subjects_omitted = legacy_snapshot.subjects_omitted;
    if !snapshot.deleted_subjects.is_empty()
        && !snapshot
            .reasons
            .iter()
            .any(|reason| reason == "endpoint_deleted")
    {
        snapshot.reasons.push("endpoint_deleted".to_string());
    }
    let report = TcpConnectionUsageWindowView {
        window_start: snapshot.window_start.to_rfc3339(),
        window_end: snapshot.window_end.to_rfc3339(),
        warnings: legacy_report.warnings,
        endpoints: legacy_report.endpoints,
        per_endpoint_series: legacy_report.per_endpoint_series,
    };
    Ok(Some(admin_tcp_response(
        node.clone(),
        report,
        snapshot,
        compact,
    )))
}
