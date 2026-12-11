//! Signed, owner-local issuance of a Hysteria2 self-signed certificate.
//!
//! The private key never leaves the node that serves the endpoint. The cluster leader asks the
//! owning node to sign its own `access_host`; only the public certificate and its pin travel back.

use axum::{Extension, Json};

use super::*;
use crate::http::endpoint_requests::{Hysteria2TlsIssueRequest, Hysteria2TlsIssueResponse};

pub(super) async fn admin_internal_hysteria2_self_signed_certificate(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    ApiJson(request): ApiJson<Hysteria2TlsIssueRequest>,
) -> Result<Json<Hysteria2TlsIssueResponse>, ApiError> {
    let Some(Extension(internal)) = internal else {
        return Err(ApiError::unauthorized("internal auth required"));
    };
    let Some(verified) = internal.verified.as_ref() else {
        return Err(ApiError::unauthorized("internal auth required"));
    };
    if verified.context.route != crate::internal_auth::InternalRoute::MeshV2
        || verified.context.target_id != state.cluster.node_id
    {
        return Err(ApiError::unauthorized(
            "hysteria2 certificate route is invalid",
        ));
    }
    let (sender_is_member, local_host) = {
        let store = state.store.lock().await;
        (
            store.get_node(&verified.context.sender_id).is_some(),
            store
                .get_node(&state.cluster.node_id)
                .map(|node| node.access_host.clone()),
        )
    };
    if !sender_is_member {
        return Err(ApiError::unauthorized(
            "hysteria2 certificate sender is not a cluster member",
        ));
    }
    let Some(local_host) = local_host else {
        return Err(ApiError::internal("local node is not registered"));
    };
    let host = request.host.trim().trim_end_matches('.');
    let local_host = local_host.trim().trim_end_matches('.');
    if host.is_empty() || !host.eq_ignore_ascii_case(local_host) {
        return Err(ApiError::invalid_request(
            "self-signed certificate host must match this node's access_host",
        ));
    }
    let material = crate::protocol::generate_hysteria2_self_signed(host, &state.config.data_dir)
        .map_err(|error| {
            ApiError::internal(format!(
                "self-signed certificate generation failed: {error}"
            ))
        })?;
    Ok(Json(Hysteria2TlsIssueResponse {
        cert_pem: material.cert_pem,
        pin_sha256: material.pin_sha256,
    }))
}
