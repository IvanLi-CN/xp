use axum::{
    Json,
    extract::{Extension, Path, Query},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use super::{
    ApiError, ApiJson, AppState, CLUSTER_RUNTIME_FANOUT_TIMEOUT,
    mesh::{
        MeshCapabilityProbeResponse, send_mesh_internal_capability_read,
        send_mesh_internal_resource_read,
    },
};
use crate::resource_monitoring::{
    ResourceHistoryResponse, ResourcePolicy, ResourceRecentSeries, ResourceRole, ResourceSnapshot,
    unsupported_snapshot, validate_history_metric,
};

mod query;

use self::query::{ResourceSeriesQuery, ResourceSnapshotQuery};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AdminNodesResourcesResponse {
    partial: bool,
    unreachable_nodes: Vec<String>,
    items: Vec<ResourceSnapshot>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ResourceHistoryQuery {
    metric: String,
    role: Option<ResourceRole>,
    from: Option<i64>,
    to: Option<i64>,
    resolution: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ResourcePolicyUpdateRequest {
    expected_revision: u64,
    policy: ResourcePolicy,
}

pub(super) async fn admin_list_nodes_resources(
    Extension(state): Extension<AppState>,
    Query(query): Query<ResourceSnapshotQuery>,
) -> Result<Json<AdminNodesResourcesResponse>, ApiError> {
    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let mut items = Vec::new();
    let mut unreachable_nodes = Vec::new();
    for node in nodes {
        if node.node_id == state.cluster.node_id {
            let snapshot = state.resource_monitoring.current().await;
            items.push(if query.extended() {
                snapshot
            } else {
                snapshot.into_legacy_ingress_view()
            });
            continue;
        }
        let mut path = "/api/admin/_internal/nodes/resources/local".to_string();
        if query.extended() {
            path.push('?');
            path.push_str(crate::resource_monitoring::RESOURCE_SNAPSHOT_ROLE_SET_QUERY);
            path.push('=');
            path.push_str(crate::resource_monitoring::RESOURCE_SNAPSHOT_ROLE_SET_INGRESS_RUNTIME);
        }
        let response = send_mesh_internal_resource_read(
            &state,
            &state.mesh_client,
            &node,
            path,
            CLUSTER_RUNTIME_FANOUT_TIMEOUT,
        )
        .await;
        match response {
            Ok(response) if response.status().is_success() => {
                match response.json::<ResourceSnapshot>().await {
                    Ok(snapshot)
                        if snapshot.node_id == node.node_id
                            && snapshot.validate_wire_shape().is_ok() =>
                    {
                        items.push(if query.extended() {
                            snapshot
                        } else {
                            snapshot.into_legacy_ingress_view()
                        });
                    }
                    Err(_) => unreachable_nodes.push(node.node_id),
                    Ok(_) => unreachable_nodes.push(node.node_id),
                }
            }
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                match classify_resource_response(
                    response.status(),
                    Some(resource_capability_status(&state, &node).await),
                ) {
                    ResourceResponseDisposition::Unsupported => {
                        items.push(unsupported_snapshot(&node.node_id));
                    }
                    ResourceResponseDisposition::Remote(_) => {
                        unreachable_nodes.push(node.node_id);
                    }
                    ResourceResponseDisposition::Success => unreachable_nodes.push(node.node_id),
                }
            }
            _ => unreachable_nodes.push(node.node_id),
        }
    }
    items.sort_by(|left, right| left.node_id.cmp(&right.node_id));
    unreachable_nodes.sort();
    unreachable_nodes.dedup();
    Ok(Json(AdminNodesResourcesResponse {
        partial: !unreachable_nodes.is_empty(),
        unreachable_nodes,
        items,
    }))
}

pub(super) async fn admin_get_node_resources(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<ResourceSnapshotQuery>,
) -> Result<Json<ResourceSnapshot>, ApiError> {
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    if node.node_id == state.cluster.node_id {
        let snapshot = state.resource_monitoring.current().await;
        return Ok(Json(if query.extended() {
            snapshot
        } else {
            snapshot.into_legacy_ingress_view()
        }));
    }
    let mut path = "/api/admin/_internal/nodes/resources/local".to_string();
    if query.extended() {
        path.push('?');
        path.push_str(crate::resource_monitoring::RESOURCE_SNAPSHOT_ROLE_SET_QUERY);
        path.push('=');
        path.push_str(crate::resource_monitoring::RESOURCE_SNAPSHOT_ROLE_SET_INGRESS_RUNTIME);
    }
    let response = send_mesh_internal_resource_read(
        &state,
        &state.mesh_client,
        &node,
        path,
        CLUSTER_RUNTIME_FANOUT_TIMEOUT,
    )
    .await?;
    let capability_status = if response.status() == StatusCode::NOT_FOUND {
        Some(resource_capability_status(&state, &node).await)
    } else {
        None
    };
    match classify_resource_response(response.status(), capability_status) {
        ResourceResponseDisposition::Unsupported => {
            return Ok(Json(unsupported_snapshot(&node_id)));
        }
        ResourceResponseDisposition::Remote(status) => {
            return Err(remote_resource_error(&node_id, status));
        }
        ResourceResponseDisposition::Success => {}
    }
    let snapshot = response
        .json::<ResourceSnapshot>()
        .await
        .map_err(|_| malformed_resource_response_error(&node_id))?;
    snapshot
        .validate_wire_shape()
        .map_err(|_| malformed_resource_response_error(&node_id))?;
    if snapshot.node_id != node_id {
        return Err(malformed_resource_response_error(&node_id));
    }
    Ok(Json(if query.extended() {
        snapshot
    } else {
        snapshot.into_legacy_ingress_view()
    }))
}

pub(super) async fn admin_get_node_resources_recent(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<ResourceSeriesQuery>,
) -> Result<Json<ResourceRecentSeries>, ApiError> {
    validate_history_metric(&query.metric, query.role).map_err(ApiError::invalid_request)?;
    if query.role.is_some_and(|role| !query.allows_role(role)) {
        return Ok(Json(unsupported_recent_series(&query.metric, None)));
    }
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    if node.node_id == state.cluster.node_id {
        return Ok(Json(
            state
                .resource_monitoring
                .recent(&query.metric, query.role)
                .await,
        ));
    }
    let mut path = format!(
        "/api/admin/_internal/nodes/resources/local/recent?metric={}",
        query.metric
    );
    if let Some(role) = query.role {
        path.push_str("&role=");
        path.push_str(role.as_str());
    }
    if query.extended() {
        path.push('&');
        path.push_str(crate::resource_monitoring::RESOURCE_SNAPSHOT_ROLE_SET_QUERY);
        path.push('=');
        path.push_str(crate::resource_monitoring::RESOURCE_SNAPSHOT_ROLE_SET_INGRESS_RUNTIME);
    }
    let response = send_mesh_internal_resource_read(
        &state,
        &state.mesh_client,
        &node,
        path,
        CLUSTER_RUNTIME_FANOUT_TIMEOUT,
    )
    .await?;
    let capability_status = if response.status() == StatusCode::NOT_FOUND {
        Some(resource_capability_status(&state, &node).await)
    } else {
        None
    };
    match classify_resource_response(response.status(), capability_status) {
        ResourceResponseDisposition::Unsupported => {
            return Ok(Json(unsupported_recent_series(&query.metric, query.role)));
        }
        ResourceResponseDisposition::Remote(status) => {
            return Err(remote_resource_error(&node_id, status));
        }
        ResourceResponseDisposition::Success => {}
    }
    let series = response
        .json::<ResourceRecentSeries>()
        .await
        .map_err(|_| malformed_resource_response_error(&node_id))?;
    series
        .validate_wire_shape(&query.metric, query.role)
        .map_err(|_| malformed_resource_response_error(&node_id))?;
    Ok(Json(series))
}

pub(super) async fn admin_get_node_resources_history(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<ResourceHistoryQuery>,
) -> Result<Json<ResourceHistoryResponse>, ApiError> {
    validate_history_metric(&query.metric, query.role).map_err(ApiError::invalid_request)?;
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    let limit = query.limit.unwrap_or(1_500).clamp(1, 1_500);
    validate_resolution(query.resolution.as_deref())?;
    let now = chrono::Utc::now().timestamp().max(0) as u64;
    let start = query
        .from
        .unwrap_or_else(|| now.saturating_sub(24 * 60 * 60) as i64)
        .max(0) as u64;
    let end = query.to.unwrap_or(now as i64).max(0) as u64;
    if start > end {
        return Err(ApiError::invalid_request(
            "resource history from must be before to",
        ));
    }
    let start_i64 = i64::try_from(start).unwrap_or(i64::MAX);
    let end_i64 = i64::try_from(end).unwrap_or(i64::MAX);
    if node.node_id == state.cluster.node_id {
        return Ok(Json(
            state
                .resource_monitoring
                .history(
                    query.metric,
                    query.role,
                    limit,
                    Some(start_i64),
                    Some(end_i64),
                    query.resolution,
                )
                .await,
        ));
    }
    let mut path = format!(
        "/api/admin/_internal/nodes/resources/local/history?metric={}&limit={limit}",
        query.metric
    );
    if let Some(role) = query.role {
        path.push_str("&role=");
        path.push_str(role.as_str());
    }
    path.push_str(&format!("&from={start_i64}&to={end_i64}"));
    if let Some(resolution) = query.resolution {
        path.push_str("&resolution=");
        path.push_str(&resolution);
    }
    let response = send_mesh_internal_resource_read(
        &state,
        &state.mesh_client,
        &node,
        path,
        CLUSTER_RUNTIME_FANOUT_TIMEOUT,
    )
    .await?;
    let capability_status = if response.status() == StatusCode::NOT_FOUND {
        Some(resource_capability_status(&state, &node).await)
    } else {
        None
    };
    match classify_resource_response(response.status(), capability_status) {
        ResourceResponseDisposition::Unsupported => {
            return Err(ApiError::new(
                "resource_monitoring_unsupported",
                StatusCode::NOT_IMPLEMENTED,
                "node does not expose resource monitoring",
            )
            .with_detail("failure_layer", "unknown")
            .with_detail("cause", "capability_unsupported")
            .with_detail("confidence", "confirmed")
            .with_detail("target_node_id", node_id.as_str())
            .with_detail("attempted_path", "unknown")
            .with_detail("dispatch_state", "verified_remote_response")
            .with_detail("retryable", false)
            .with_detail("support_id", crate::id::new_ulid_string()));
        }
        ResourceResponseDisposition::Remote(status) => {
            return Err(remote_resource_error(&node_id, status));
        }
        ResourceResponseDisposition::Success => {}
    }
    let history = response
        .json::<ResourceHistoryResponse>()
        .await
        .map_err(|_| malformed_resource_response_error(&node_id))?;
    history
        .validate_wire_shape(&query.metric, query.role)
        .map_err(|_| malformed_resource_response_error(&node_id))?;
    Ok(Json(history))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceCapabilityStatus {
    Supported,
    Unsupported,
    Unknown,
}

#[derive(Debug, Deserialize)]
struct InternalCapabilitiesResponse {
    capabilities: Vec<String>,
}

async fn resource_capability_status(
    state: &AppState,
    node: &crate::domain::Node,
) -> ResourceCapabilityStatus {
    let probe = send_mesh_internal_capability_read(
        state,
        &state.mesh_client,
        node,
        CLUSTER_RUNTIME_FANOUT_TIMEOUT,
    )
    .await;
    let Ok(probe) = probe else {
        return ResourceCapabilityStatus::Unknown;
    };
    let MeshCapabilityProbeResponse::Verified { response, deadline } = probe else {
        return ResourceCapabilityStatus::Unsupported;
    };
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return classify_resource_capability(status, None);
    }
    if !status.is_success() {
        return classify_resource_capability(status, None);
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let Ok(body) = super::bounded_json::read_bounded_internal_json::<InternalCapabilitiesResponse>(
        response, remaining,
    )
    .await
    else {
        return ResourceCapabilityStatus::Unknown;
    };
    classify_resource_capability(status, Some(&body.capabilities))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceResponseDisposition {
    Success,
    Unsupported,
    Remote(StatusCode),
}

fn classify_resource_response(
    status: StatusCode,
    capability_status: Option<ResourceCapabilityStatus>,
) -> ResourceResponseDisposition {
    if status == StatusCode::NOT_FOUND
        && matches!(
            capability_status,
            Some(ResourceCapabilityStatus::Unsupported)
        )
    {
        return ResourceResponseDisposition::Unsupported;
    }
    if status.is_success() {
        ResourceResponseDisposition::Success
    } else {
        ResourceResponseDisposition::Remote(status)
    }
}

fn classify_resource_capability(
    status: StatusCode,
    capabilities: Option<&[String]>,
) -> ResourceCapabilityStatus {
    if status == StatusCode::NOT_FOUND {
        return ResourceCapabilityStatus::Unsupported;
    }
    if !status.is_success() {
        return ResourceCapabilityStatus::Unknown;
    }
    let Some(capabilities) = capabilities else {
        return ResourceCapabilityStatus::Unknown;
    };
    if capabilities
        .iter()
        .any(|capability| capability == "admin.resource-monitoring")
    {
        ResourceCapabilityStatus::Supported
    } else {
        ResourceCapabilityStatus::Unsupported
    }
}

fn remote_resource_error(node_id: &str, target_status: StatusCode) -> ApiError {
    ApiError::new(
        "remote_node_error",
        target_status,
        "the target node returned a resource error",
    )
    .with_detail("failure_layer", "remote_node")
    .with_detail("cause", "remote_resource_error")
    .with_detail("confidence", "confirmed")
    .with_detail("target_node_id", node_id)
    // The peer client may complete through Mesh, Reverse, or Public fallback. The
    // response type currently does not carry that route, so keep the diagnostic honest.
    .with_detail("attempted_path", "unknown")
    .with_detail("dispatch_state", "verified_remote_response")
    .with_detail(
        "retryable",
        target_status == StatusCode::TOO_MANY_REQUESTS || target_status.is_server_error(),
    )
    .with_detail("target_status", target_status.as_u16())
    .with_detail("support_id", crate::id::new_ulid_string())
}

fn malformed_resource_response_error(node_id: &str) -> ApiError {
    ApiError::new(
        "peer_protocol_rejected",
        StatusCode::BAD_GATEWAY,
        "peer resource response could not be decoded",
    )
    .with_detail("failure_layer", "peer_protocol")
    .with_detail("cause", "protocol_rejected")
    .with_detail("confidence", "confirmed")
    .with_detail("target_node_id", node_id)
    .with_detail("attempted_path", "unknown")
    .with_detail("dispatch_state", "dispatched_no_verified_response")
    .with_detail("retryable", true)
    .with_detail("support_id", crate::id::new_ulid_string())
}

fn unsupported_recent_series(metric: &str, role: Option<ResourceRole>) -> ResourceRecentSeries {
    ResourceRecentSeries {
        metric: metric.to_string(),
        role,
        resolution: "15s".to_string(),
        points: Vec::new(),
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::{
        ResourceCapabilityStatus, ResourceResponseDisposition, classify_resource_capability,
        classify_resource_response, remote_resource_error,
    };

    #[test]
    fn resource_404_is_unsupported_only_after_capability_probe() {
        assert_eq!(
            classify_resource_response(
                StatusCode::NOT_FOUND,
                Some(ResourceCapabilityStatus::Unsupported),
            ),
            ResourceResponseDisposition::Unsupported
        );
        assert_eq!(
            classify_resource_response(
                StatusCode::NOT_FOUND,
                Some(ResourceCapabilityStatus::Supported),
            ),
            ResourceResponseDisposition::Remote(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            classify_resource_response(
                StatusCode::NOT_FOUND,
                Some(ResourceCapabilityStatus::Unknown),
            ),
            ResourceResponseDisposition::Remote(StatusCode::NOT_FOUND)
        );
    }

    #[test]
    fn capability_route_404_is_legacy_unsupported_but_remote_404_is_preserved() {
        assert_eq!(
            classify_resource_capability(StatusCode::NOT_FOUND, None),
            ResourceCapabilityStatus::Unsupported
        );
        assert_eq!(
            classify_resource_capability(
                StatusCode::OK,
                Some(&["admin.resource-monitoring".to_string()]),
            ),
            ResourceCapabilityStatus::Supported
        );
        assert_eq!(
            classify_resource_capability(StatusCode::OK, None),
            ResourceCapabilityStatus::Unknown
        );
        assert_eq!(
            classify_resource_capability(StatusCode::INTERNAL_SERVER_ERROR, None),
            ResourceCapabilityStatus::Unknown
        );

        let remote = remote_resource_error("node-a", StatusCode::NOT_FOUND);
        assert_eq!(remote.code, "remote_node_error");
        assert_eq!(remote.status, StatusCode::NOT_FOUND);
        assert_eq!(remote.details["failure_layer"], "remote_node");
        assert_eq!(remote.details["target_status"], 404);
        assert_eq!(remote.details["attempted_path"], "unknown");
    }

    #[test]
    fn malformed_verified_resource_payload_is_safe_protocol_error() {
        let error = super::malformed_resource_response_error("node-a");
        assert_eq!(error.code, "peer_protocol_rejected");
        assert_eq!(error.status, StatusCode::BAD_GATEWAY);
        assert_eq!(error.message, "peer resource response could not be decoded");
        assert_eq!(error.details["failure_layer"], "peer_protocol");
        assert_eq!(
            error.details["dispatch_state"],
            "dispatched_no_verified_response"
        );
        assert_eq!(error.details["target_node_id"], "node-a");
        assert!(error.details["support_id"].as_str().is_some());
    }
}

pub(super) async fn admin_get_resource_policy(
    Extension(state): Extension<AppState>,
) -> Result<Json<ResourcePolicy>, ApiError> {
    Ok(Json(state.resource_monitoring.effective_policy().await))
}

pub(super) async fn admin_put_resource_policy(
    Extension(state): Extension<AppState>,
    ApiJson(request): ApiJson<ResourcePolicyUpdateRequest>,
) -> Result<Json<ResourcePolicy>, ApiError> {
    request
        .policy
        .validate()
        .map_err(ApiError::invalid_request)?;
    if request
        .policy
        .role_overrides
        .contains_key(&ResourceRole::XpProxy)
    {
        super::join_capability::require_resource_xp_proxy_role_on_voters(&state).await?;
    }
    let mut policy = request.policy;
    policy.revision = request.expected_revision.saturating_add(1);
    super::raft_write(
        &state,
        crate::state::DesiredStateCommand::SetResourcePolicy {
            policy: policy.clone(),
            expected_revision: request.expected_revision,
        },
    )
    .await?;
    if let Err(error) = state.resource_monitoring.sync_policy(&policy).await {
        tracing::warn!(
            ?error,
            "resource policy cache update failed after Raft commit"
        );
    }
    Ok(Json(policy))
}

pub(super) async fn admin_internal_get_local_node_resources(
    Extension(state): Extension<AppState>,
    Query(query): Query<ResourceSnapshotQuery>,
) -> Result<Json<ResourceSnapshot>, ApiError> {
    let snapshot = state.resource_monitoring.current().await;
    Ok(Json(if query.extended() {
        snapshot
    } else {
        snapshot.into_legacy_ingress_view()
    }))
}

pub(super) async fn admin_internal_get_local_node_resources_recent(
    Extension(state): Extension<AppState>,
    Query(query): Query<ResourceSeriesQuery>,
) -> Result<Json<ResourceRecentSeries>, ApiError> {
    validate_history_metric(&query.metric, query.role).map_err(ApiError::invalid_request)?;
    if query.role.is_some_and(|role| !query.allows_role(role)) {
        return Ok(Json(unsupported_recent_series(&query.metric, None)));
    }
    Ok(Json(
        state
            .resource_monitoring
            .recent(&query.metric, query.role)
            .await,
    ))
}

pub(super) async fn admin_internal_get_local_node_resources_history(
    Extension(state): Extension<AppState>,
    Query(query): Query<ResourceHistoryQuery>,
) -> Result<Json<ResourceHistoryResponse>, ApiError> {
    validate_history_metric(&query.metric, query.role).map_err(ApiError::invalid_request)?;
    let limit = query.limit.unwrap_or(1_500).clamp(1, 1_500);
    validate_resolution(query.resolution.as_deref())?;
    Ok(Json(
        state
            .resource_monitoring
            .history(
                query.metric,
                query.role,
                limit,
                query.from,
                query.to,
                query.resolution,
            )
            .await,
    ))
}

fn validate_resolution(resolution: Option<&str>) -> Result<(), ApiError> {
    match resolution {
        None | Some("auto") | Some("1m") | Some("15m") | Some("1h") => Ok(()),
        Some(_) => Err(ApiError::invalid_request(
            "resource history resolution must be auto, 1m, 15m, or 1h",
        )),
    }
}
