//! Admin CRUD, multi-node Peer Candidate aggregation, and internal candidate query routes.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    routing::{get, patch, post},
};
use futures_util::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};

use super::{
    ApiError, ApiJson, AppState, bounded_json::read_bounded_internal_json_with_limit,
    deserialize_optional_string, join_capability, mesh::send_mesh_internal_read, raft_write,
};
use crate::{
    domain::{
        ExportedSubnet, VirtualLan, VirtualLanPeer, default_virtual_lan_payload_mtu,
        validate_peer_public_key,
    },
    id::new_ulid_string,
    state::{DesiredStateApplyResult, DesiredStateCommand},
    vlan_candidates::LocalPeerCandidate,
};

const CANDIDATE_FANOUT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CANDIDATE_RESPONSE_BYTES: usize = 1024 * 1024;
const CANDIDATE_FANOUT_CONCURRENCY: usize = 4;

pub(super) fn routes() -> Router {
    Router::new()
        .route(
            "/_internal/virtual-lans/candidates",
            get(admin_internal_list_candidates),
        )
        .route("/virtual-lans/candidates", get(admin_list_candidates))
        .route(
            "/users/{user_id}/vlan-candidates",
            get(admin_list_user_candidates),
        )
        .route(
            "/users/{user_id}/vlan-peers/revoke-key",
            post(admin_revoke_user_peer_key),
        )
        .route(
            "/virtual-lans",
            get(admin_list_virtual_lans).post(admin_create_virtual_lan),
        )
        .route(
            "/virtual-lans/{vlan_id}",
            get(admin_get_virtual_lan)
                .patch(admin_patch_virtual_lan)
                .delete(admin_delete_virtual_lan),
        )
        .route(
            "/virtual-lans/{vlan_id}/peers",
            post(admin_create_virtual_lan_peer),
        )
        .route(
            "/virtual-lans/{vlan_id}/peers/{peer_id}",
            patch(admin_patch_virtual_lan_peer).delete(admin_delete_virtual_lan_peer),
        )
}

#[derive(Debug, Deserialize)]
struct CandidateQuery {
    user_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct InternalCandidateResponse {
    node_id: String,
    items: Vec<LocalPeerCandidate>,
}

#[derive(Debug, Clone, Serialize)]
struct AggregatedPeerCandidate {
    user_id: String,
    public_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    peer_name: Option<String>,
    version: String,
    first_seen_at: String,
    last_seen_at: String,
    observed_node_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CandidateListResponse {
    items: Vec<AggregatedPeerCandidate>,
    unreachable_nodes: Vec<String>,
    partial: bool,
}

#[derive(Debug, Serialize)]
struct VirtualLanSummary {
    #[serde(flatten)]
    vlan: VirtualLan,
    peer_count: usize,
}

#[derive(Debug, Deserialize)]
struct CreateVirtualLanRequest {
    vlan_id: String,
    name: String,
    #[serde(default)]
    virtual_ipv4_cidr: Option<String>,
    #[serde(default)]
    virtual_ipv6_cidr: Option<String>,
    hub_node_id: String,
    #[serde(default = "default_virtual_lan_payload_mtu")]
    payload_mtu: u16,
}

#[derive(Debug, Deserialize)]
struct PatchVirtualLanRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    payload_mtu: Option<u16>,
    #[serde(default)]
    hub_node_id: Option<String>,
    #[serde(default)]
    virtual_ipv4_cidr: Option<String>,
    #[serde(default)]
    virtual_ipv6_cidr: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CreateVirtualLanPeerRequest {
    user_id: String,
    public_key: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    virtual_ipv4: Option<String>,
    #[serde(default)]
    virtual_ipv6: Option<String>,
    #[serde(default)]
    exported_subnets: Vec<ExportedSubnet>,
}

#[derive(Debug, Deserialize)]
struct PatchVirtualLanPeerRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    virtual_ipv4: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    virtual_ipv6: Option<Option<String>>,
    #[serde(default)]
    exported_subnets: Option<Vec<ExportedSubnet>>,
}

#[derive(Debug, Deserialize)]
struct RevokePeerKeyRequest {
    public_key: String,
}

async fn admin_internal_list_candidates(
    Extension(state): Extension<AppState>,
    Query(query): Query<CandidateQuery>,
) -> Json<InternalCandidateResponse> {
    let items = state.vlan_candidates.list(query.user_id.as_deref());
    Json(InternalCandidateResponse {
        node_id: state.cluster.node_id.clone(),
        items,
    })
}

async fn admin_list_candidates(
    Extension(state): Extension<AppState>,
    Query(query): Query<CandidateQuery>,
) -> Result<Json<CandidateListResponse>, ApiError> {
    if let Some(user_id) = query.user_id.as_deref() {
        ensure_user_exists(&state, user_id).await?;
    }
    Ok(Json(
        fanout_candidates(&state, query.user_id.as_deref()).await,
    ))
}

async fn admin_list_user_candidates(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<CandidateListResponse>, ApiError> {
    ensure_user_exists(&state, &user_id).await?;
    Ok(Json(fanout_candidates(&state, Some(&user_id)).await))
}

async fn ensure_user_exists(state: &AppState, user_id: &str) -> Result<(), ApiError> {
    let exists = state.store.lock().await.get_user(user_id).is_some();
    if !exists {
        return Err(ApiError::not_found(format!("user not found: {user_id}")));
    }
    Ok(())
}

struct MergedEntry {
    peer_name: Option<String>,
    version: String,
    first_seen_at: String,
    last_seen_at: String,
    last_seen_unix: i64,
    observed_node_ids: BTreeSet<String>,
}

async fn fanout_candidates(state: &AppState, user_id: Option<&str>) -> CandidateListResponse {
    let local_node_id = state.cluster.node_id.clone();
    let local_items = state.vlan_candidates.list(user_id);
    let nodes = state.store.lock().await.list_nodes();
    let path_and_query = match user_id {
        Some(uid) => format!(
            "/api/admin/_internal/virtual-lans/candidates?user_id={}",
            urlencoding_query_component(uid)
        ),
        None => "/api/admin/_internal/virtual-lans/candidates".to_string(),
    };

    let mut merged = BTreeMap::<(String, String), MergedEntry>::new();
    merge_candidate_batch(&mut merged, &local_node_id, local_items);

    let remote_nodes: Vec<_> = nodes
        .into_iter()
        .filter(|node| node.node_id != local_node_id)
        .collect();
    let results = stream::iter(remote_nodes.into_iter().map(|node| {
        let state = state.clone();
        let path_and_query = path_and_query.clone();
        async move {
            if node.api_base_url.trim().is_empty() {
                return Err(node.node_id);
            }
            let response = send_mesh_internal_read(
                &state,
                &state.mesh_client,
                &node,
                path_and_query,
                CANDIDATE_FANOUT_TIMEOUT,
            )
            .await
            .map_err(|_| node.node_id.clone())?;
            if !response.status().is_success() {
                return Err(node.node_id);
            }
            let body = read_bounded_internal_json_with_limit::<InternalCandidateResponse>(
                response,
                CANDIDATE_FANOUT_TIMEOUT,
                MAX_CANDIDATE_RESPONSE_BYTES,
            )
            .await
            .map_err(|_| node.node_id.clone())?;
            Ok((node.node_id, body.items))
        }
    }))
    .buffer_unordered(CANDIDATE_FANOUT_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;

    let mut unreachable_nodes = Vec::new();
    for result in results {
        match result {
            Ok((node_id, items)) => merge_candidate_batch(&mut merged, &node_id, items),
            Err(node_id) => unreachable_nodes.push(node_id),
        }
    }
    unreachable_nodes.sort();

    let mut items: Vec<(i64, AggregatedPeerCandidate)> = merged
        .into_iter()
        .map(|((uid, public_key), entry)| {
            (
                entry.last_seen_unix,
                AggregatedPeerCandidate {
                    user_id: uid,
                    public_key,
                    peer_name: entry.peer_name,
                    version: entry.version,
                    first_seen_at: entry.first_seen_at,
                    last_seen_at: entry.last_seen_at,
                    observed_node_ids: entry.observed_node_ids.into_iter().collect(),
                },
            )
        })
        .collect();
    items.sort_by(|(ts_a, a), (ts_b, b)| {
        ts_b.cmp(ts_a)
            .then_with(|| a.user_id.cmp(&b.user_id))
            .then_with(|| a.public_key.cmp(&b.public_key))
    });
    let partial = !unreachable_nodes.is_empty();
    CandidateListResponse {
        items: items.into_iter().map(|(_, item)| item).collect(),
        unreachable_nodes,
        partial,
    }
}

fn merge_candidate_batch(
    merged: &mut BTreeMap<(String, String), MergedEntry>,
    node_id: &str,
    items: Vec<LocalPeerCandidate>,
) {
    for item in items {
        let key = (item.user_id, item.public_key);
        match merged.get_mut(&key) {
            Some(entry) => {
                entry.observed_node_ids.insert(node_id.to_string());
                if item.first_seen_at < entry.first_seen_at {
                    entry.first_seen_at = item.first_seen_at;
                }
                if item.last_seen_unix >= entry.last_seen_unix {
                    entry.last_seen_unix = item.last_seen_unix;
                    entry.last_seen_at = item.last_seen_at;
                    entry.version = item.version;
                    if item.peer_name.is_some() {
                        entry.peer_name = item.peer_name;
                    }
                } else if entry.peer_name.is_none() && item.peer_name.is_some() {
                    entry.peer_name = item.peer_name;
                }
            }
            None => {
                let mut observed_node_ids = BTreeSet::new();
                observed_node_ids.insert(node_id.to_string());
                merged.insert(
                    key,
                    MergedEntry {
                        peer_name: item.peer_name,
                        version: item.version,
                        first_seen_at: item.first_seen_at,
                        last_seen_at: item.last_seen_at,
                        last_seen_unix: item.last_seen_unix,
                        observed_node_ids,
                    },
                );
            }
        }
    }
}

fn urlencoding_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn admin_list_virtual_lans(Extension(state): Extension<AppState>) -> Json<serde_json::Value> {
    let store = state.store.lock().await;
    let vlans = store.list_virtual_lans();
    let peers = store.list_virtual_lan_peers();
    let items: Vec<VirtualLanSummary> = vlans
        .into_iter()
        .map(|vlan| {
            let peer_count = peers.iter().filter(|p| p.vlan_id == vlan.vlan_id).count();
            VirtualLanSummary { vlan, peer_count }
        })
        .collect();
    Json(serde_json::json!({ "items": items }))
}

async fn admin_get_virtual_lan(
    Extension(state): Extension<AppState>,
    Path(vlan_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = state.store.lock().await;
    let vlan = store
        .get_virtual_lan(&vlan_id)
        .ok_or_else(|| ApiError::not_found(format!("virtual lan not found: {vlan_id}")))?;
    let peers = store.list_peers_for_vlan(&vlan_id);
    Ok(Json(serde_json::json!({ "vlan": vlan, "peers": peers })))
}

async fn admin_create_virtual_lan(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<CreateVirtualLanRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    let hub_node = state
        .store
        .lock()
        .await
        .get_node(&req.hub_node_id)
        .ok_or_else(|| ApiError::not_found(format!("node not found: {}", req.hub_node_id)))?;
    join_capability::require_virtual_lan_hub_on_node(&state, &hub_node).await?;
    let vlan = VirtualLan {
        vlan_id: req.vlan_id,
        name: req.name,
        virtual_ipv4_cidr: req.virtual_ipv4_cidr,
        virtual_ipv6_cidr: req.virtual_ipv6_cidr,
        hub_node_id: req.hub_node_id,
        payload_mtu: req.payload_mtu,
    };
    let out = raft_write(&state, DesiredStateCommand::CreateVirtualLan { vlan }).await?;
    let DesiredStateApplyResult::VirtualLanUpserted { vlan } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    state.reconcile.request_full();
    Ok(Json(serde_json::json!({ "vlan": vlan })))
}

async fn admin_patch_virtual_lan(
    Extension(state): Extension<AppState>,
    Path(vlan_id): Path<String>,
    ApiJson(req): ApiJson<PatchVirtualLanRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    let current = state
        .store
        .lock()
        .await
        .get_virtual_lan(&vlan_id)
        .ok_or_else(|| ApiError::not_found(format!("virtual lan not found: {vlan_id}")))?;
    if let Some(new_hub_id) = req.hub_node_id.as_deref()
        && new_hub_id != current.hub_node_id
    {
        let hub_node = state
            .store
            .lock()
            .await
            .get_node(new_hub_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {new_hub_id}")))?;
        join_capability::require_virtual_lan_hub_on_node(&state, &hub_node).await?;
    }
    let out = raft_write(
        &state,
        DesiredStateCommand::PatchVirtualLan {
            vlan_id,
            name: req.name,
            payload_mtu: req.payload_mtu,
            hub_node_id: req.hub_node_id,
            virtual_ipv4_cidr: req.virtual_ipv4_cidr,
            virtual_ipv6_cidr: req.virtual_ipv6_cidr,
        },
    )
    .await?;
    let DesiredStateApplyResult::VirtualLanPatched {
        vlan,
        peers_missing_hub_membership,
    } = out
    else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    state.reconcile.request_full();
    Ok(Json(serde_json::json!({
        "vlan": vlan,
        "peers_missing_hub_membership": peers_missing_hub_membership
    })))
}

async fn admin_delete_virtual_lan(
    Extension(state): Extension<AppState>,
    Path(vlan_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    let out = raft_write(
        &state,
        DesiredStateCommand::DeleteVirtualLan {
            vlan_id: vlan_id.clone(),
        },
    )
    .await?;
    let DesiredStateApplyResult::VirtualLanDeleted { deleted } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    if !deleted {
        return Err(ApiError::not_found(format!(
            "virtual lan not found: {vlan_id}"
        )));
    }
    state.reconcile.request_full();
    Ok(Json(serde_json::json!({ "deleted": true })))
}

async fn admin_create_virtual_lan_peer(
    Extension(state): Extension<AppState>,
    Path(vlan_id): Path<String>,
    ApiJson(req): ApiJson<CreateVirtualLanPeerRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    let default_name = {
        let store = state.store.lock().await;
        store
            .get_user(&req.user_id)
            .map(|u| u.display_name)
            .unwrap_or_else(|| req.public_key.chars().take(8).collect())
    };
    let name = req
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_name);
    let peer = VirtualLanPeer {
        peer_id: format!("peer_{}", new_ulid_string()),
        vlan_id,
        user_id: req.user_id,
        public_key: req.public_key,
        name,
        virtual_ipv4: req.virtual_ipv4,
        virtual_ipv6: req.virtual_ipv6,
        exported_subnets: req.exported_subnets,
    };
    let out = raft_write(&state, DesiredStateCommand::CreateVirtualLanPeer { peer }).await?;
    let DesiredStateApplyResult::VirtualLanPeerUpserted { peer } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    state.reconcile.request_full();
    Ok(Json(serde_json::json!({ "peer": peer })))
}

async fn admin_patch_virtual_lan_peer(
    Extension(state): Extension<AppState>,
    Path((vlan_id, peer_id)): Path<(String, String)>,
    ApiJson(req): ApiJson<PatchVirtualLanPeerRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    let out = raft_write(
        &state,
        DesiredStateCommand::PatchVirtualLanPeer {
            vlan_id,
            peer_id,
            name: req.name,
            virtual_ipv4: req.virtual_ipv4,
            virtual_ipv6: req.virtual_ipv6,
            exported_subnets: req.exported_subnets,
        },
    )
    .await?;
    let DesiredStateApplyResult::VirtualLanPeerUpserted { peer } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    state.reconcile.request_full();
    Ok(Json(serde_json::json!({ "peer": peer })))
}

async fn admin_delete_virtual_lan_peer(
    Extension(state): Extension<AppState>,
    Path((vlan_id, peer_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    let out = raft_write(
        &state,
        DesiredStateCommand::DeleteVirtualLanPeer {
            vlan_id: vlan_id.clone(),
            peer_id: peer_id.clone(),
        },
    )
    .await?;
    let DesiredStateApplyResult::VirtualLanPeerDeleted { deleted } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    if !deleted {
        return Err(ApiError::not_found(format!(
            "virtual lan peer not found: {vlan_id}/{peer_id}"
        )));
    }
    state.reconcile.request_full();
    Ok(Json(serde_json::json!({ "deleted": true })))
}

async fn admin_revoke_user_peer_key(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    ApiJson(req): ApiJson<RevokePeerKeyRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    join_capability::require_virtual_lan_admin_on_voters(&state).await?;
    validate_peer_public_key(&req.public_key).map_err(ApiError::invalid_request)?;
    let out = raft_write(
        &state,
        DesiredStateCommand::RevokeVirtualLanPeerKey {
            user_id: user_id.clone(),
            public_key: req.public_key.clone(),
        },
    )
    .await?;
    let DesiredStateApplyResult::VirtualLanPeerKeyRevoked { revoked_peer_ids } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    if !revoked_peer_ids.is_empty() {
        state.reconcile.request_full();
    }
    Ok(Json(serde_json::json!({
        "user_id": user_id,
        "public_key": req.public_key,
        "revoked_peer_ids": revoked_peer_ids
    })))
}
