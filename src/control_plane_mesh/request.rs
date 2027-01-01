use super::internal_auth::InternalRoute;
use super::*;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct MeshRequest {
    pub method: reqwest::Method,
    pub path_and_query: String,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    pub total_budget: Duration,
    pub allow_ambiguous_fallback: bool,
    pub request_id: String,
    pub route: InternalRoute,
    pub cluster_id: String,
    pub sender_id: String,
    pub updates_active_path: bool,
}

pub(crate) enum CapabilityProbeResponse {
    Verified(reqwest::Response),
    PredecessorNotFound,
}

#[derive(Debug)]
pub(crate) enum LegacyRaftRpcResponse {
    Verified(reqwest::Response),
    LegacyRouteNotFound,
}

pub(super) enum PeerRequestResponse {
    Verified(reqwest::Response),
    PredecessorNotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerDirectPath {
    RealityMesh,
    ApiBaseUrl,
}

impl MeshAwareHttpClient {
    pub(crate) async fn send_registered_public_read(
        &self,
        base_url: &str,
        path_and_query: &str,
        budget: Duration,
    ) -> Result<(reqwest::Response, Instant), MeshRequestError> {
        let url = join_url(base_url, path_and_query, true)?;
        let deadline = Instant::now() + budget;
        let response = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.public_direct
                .get(url)
                .header(reqwest::header::ACCEPT, "application/json")
                .send(),
        )
        .await
        .map_err(|_| MeshRequestError::TransportTimeout)?
        .map_err(MeshRequestError::Public)?;
        Ok((response, deadline))
    }

    /// Sends through Mesh first, then public only after a retryable transport failure.
    pub async fn send_peer_request(
        &self,
        peer: &MeshPeerTarget,
        request: MeshRequest,
        cluster_ca_key_pem: &str,
        cluster_ca_cert_pem: &str,
    ) -> Result<reqwest::Response, MeshRequestError> {
        self.send_peer_request_with_body_deadline(
            peer,
            request,
            cluster_ca_key_pem,
            cluster_ca_cert_pem,
            None,
        )
        .await
    }

    /// Sends through Mesh first, then public, with a dedicated response-body lease. The request
    /// budget still bounds admission and first-byte delivery; the lease begins once a verified
    /// response is ready for body consumption.
    pub(crate) async fn send_peer_request_with_body_lease(
        &self,
        peer: &MeshPeerTarget,
        request: MeshRequest,
        cluster_ca_key_pem: &str,
        cluster_ca_cert_pem: &str,
        body_lease: Duration,
    ) -> Result<reqwest::Response, MeshRequestError> {
        self.send_peer_request_with_body_deadline(
            peer,
            request,
            cluster_ca_key_pem,
            cluster_ca_cert_pem,
            Some(body_lease),
        )
        .await
    }

    async fn send_peer_request_with_body_deadline(
        &self,
        peer: &MeshPeerTarget,
        request: MeshRequest,
        cluster_ca_key_pem: &str,
        cluster_ca_cert_pem: &str,
        body_lease: Option<Duration>,
    ) -> Result<reqwest::Response, MeshRequestError> {
        match self
            .send_peer_request_with_legacy_not_found(
                peer,
                request,
                cluster_ca_key_pem,
                cluster_ca_cert_pem,
                false,
                gate::PublicFallbackPolicy::Always,
                body_lease,
            )
            .await?
        {
            PeerRequestResponse::Verified(response) => Ok(response),
            PeerRequestResponse::PredecessorNotFound => Err(MeshRequestError::Protocol(
                "unexpected predecessor capability response".to_string(),
            )),
        }
    }

    /// Allows a predecessor's unsigned 404 only for Raft RPCs that gained new routes in 0.10.
    /// A 0.9 peer cannot implement `/raft/pre-vote` or `/raft/transfer-leader`; its outer SPA
    /// fallback returns an unsigned 404 before the Raft auth middleware runs.
    pub(crate) async fn send_raft_rpc_request_allowing_legacy_not_found(
        &self,
        peer: &MeshPeerTarget,
        request: MeshRequest,
        cluster_ca_key_pem: &str,
        cluster_ca_cert_pem: &str,
    ) -> Result<LegacyRaftRpcResponse, MeshRequestError> {
        if request.method != reqwest::Method::POST
            || !matches!(
                request.path_and_query.as_str(),
                "/raft/pre-vote" | "/raft/transfer-leader"
            )
            || request.content_type.as_deref() != Some("application/json")
            || request.route != InternalRoute::MeshV2
        {
            return Err(MeshRequestError::Protocol(
                "legacy raft response policy is only valid for raft pre-vote or transfer-leader"
                    .to_string(),
            ));
        }
        let response = self
            .send_peer_request_with_legacy_not_found(
                peer,
                request,
                cluster_ca_key_pem,
                cluster_ca_cert_pem,
                true,
                gate::PublicFallbackPolicy::Always,
                None,
            )
            .await?;
        Ok(match response {
            PeerRequestResponse::Verified(response) => LegacyRaftRpcResponse::Verified(response),
            PeerRequestResponse::PredecessorNotFound => LegacyRaftRpcResponse::LegacyRouteNotFound,
        })
    }
}
