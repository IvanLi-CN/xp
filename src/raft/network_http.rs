use crate::{
    control_plane_mesh::{
        MeshAwareHttpClient, MeshPeerTarget, MeshRequest, MeshRequestError, PeerRequestResponse,
        build_mesh_http_client, build_unauthenticated_mesh_http_client, peer_target_from_node,
    },
    internal_auth::InternalRoute,
    mesh_telemetry::MeshTelemetryHandle,
    raft::types::{NodeId, NodeMeta, TypeConfig},
    state::JsonSnapshotStore,
};

use anyhow::Context;
use axum::http::{HeaderMap, Uri};
use openraft::type_config::alias::{SnapshotOf, VoteOf};
use openraft::{
    RaftNetworkFactory, RaftNetworkV2,
    errors::{
        RPCError, RaftError, RemoteError, ReplicationClosed, StreamingError, Unreachable,
        decompose::DecomposeResult as _,
    },
    network::{Backoff, RPCOption},
    raft::{
        AppendEntriesRequest, SnapshotResponse, TransferLeaderRequest, TransferLeaderResponse,
        VoteRequest, VoteResponse,
    },
};
use openraft_legacy::network_v1::{
    Adapter, AppendEntriesResponse, InstallSnapshotError, InstallSnapshotRequest,
    InstallSnapshotResponse, RaftNetwork as LegacyRaftNetwork,
};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct RaftMeshAuth {
    pub cluster_id: String,
    pub sender_id: String,
    pub cluster_ca_key_pem: String,
    pub cluster_ca_cert_pem: String,
    pub store: Arc<Mutex<JsonSnapshotStore>>,
}

#[derive(Clone)]
pub struct HttpNetworkFactory {
    client: MeshAwareHttpClient,
    mesh_auth: Option<RaftMeshAuth>,
}

impl HttpNetworkFactory {
    pub fn new() -> Self {
        Self {
            client: build_unauthenticated_mesh_http_client()
                .expect("build unauthenticated Mesh transport clients"),
            mesh_auth: None,
        }
    }

    pub fn from_client(client: reqwest::Client) -> Self {
        Self {
            client: MeshAwareHttpClient::new(client),
            mesh_auth: None,
        }
    }

    pub fn try_new_mtls(
        cluster_ca_pem: &str,
        node_cert_pem: &str,
        node_key_pem: &str,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            client: build_mesh_http_client(cluster_ca_pem, node_cert_pem, node_key_pem)
                .context("build Mesh transport clients")?,
            mesh_auth: None,
        })
    }

    pub fn try_new_mtls_with_mesh_auth(
        cluster_ca_pem: &str,
        node_cert_pem: &str,
        node_key_pem: &str,
        mesh_auth: RaftMeshAuth,
    ) -> anyhow::Result<Self> {
        let mut factory = Self::try_new_mtls(cluster_ca_pem, node_cert_pem, node_key_pem)?;
        factory.mesh_auth = Some(mesh_auth);
        Ok(factory)
    }

    pub fn with_mesh_observability(mut self, telemetry: MeshTelemetryHandle) -> Self {
        self.client = self.client.with_mesh_observability(telemetry);
        self
    }

    pub fn with_local_reverse_relay(
        mut self,
        node_id: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        self.client = self.client.with_local_reverse_relay(node_id, base_url);
        self
    }

    pub fn with_mesh_gate(mut self, gate: Arc<AtomicBool>) -> Self {
        self.client = self.client.with_mesh_gate(gate);
        self
    }

    pub fn with_mesh_gate_epoch(mut self, gate: Arc<AtomicBool>, epoch: Arc<AtomicU64>) -> Self {
        self.client = self.client.with_mesh_gate_epoch(gate, epoch);
        self
    }

    pub fn with_mesh_gate_lock(mut self, lock: Arc<tokio::sync::RwLock<()>>) -> Self {
        self.client = self.client.with_mesh_gate_lock(lock);
        self
    }

    pub fn with_snapshot_install_reservation(
        mut self,
        installing: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.client = self.client.with_snapshot_install_reservation(installing);
        self
    }

    pub fn with_mesh_epoch_barrier(mut self, barrier: Arc<tokio::sync::RwLock<()>>) -> Self {
        self.client = self.client.with_mesh_epoch_barrier(barrier);
        self
    }

    pub fn mesh_client(&self) -> MeshAwareHttpClient {
        self.client.clone()
    }
}

impl Default for HttpNetworkFactory {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct HttpNetwork {
    target: NodeId,
    target_node: NodeMeta,
    base: String,
    client: MeshAwareHttpClient,
    mesh_auth: Option<RaftMeshAuth>,
}

impl HttpNetwork {
    fn url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    async fn post_raft_result<
        Req: serde::Serialize,
        Resp: serde::de::DeserializeOwned,
        Err: std::error::Error + serde::de::DeserializeOwned,
    >(
        &self,
        path: &str,
        req: &Req,
        option: RPCOption,
    ) -> Result<Resp, RPCError<TypeConfig, Err>> {
        let result: Result<Resp, Err> = self.post_json(path, req, option).await.map_err(|e| {
            tracing::warn!(
                target = "xp::raft::network_http",
                target_id = self.target,
                url = %self.url(path),
                error = %e,
                "raft rpc unreachable"
            );
            RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
        })?;

        match result {
            Ok(resp) => Ok(resp),
            Err(err) => Err(RPCError::RemoteError(RemoteError::new_with_node(
                self.target,
                self.target_node.clone(),
                err,
            ))),
        }
    }

    async fn post_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        req: &Req,
        option: RPCOption,
    ) -> anyhow::Result<Resp> {
        let resp = self.post_json_raw(path, req, option).await?;
        Ok(resp.error_for_status()?.json::<Resp>().await?)
    }

    async fn post_json_raw<Req: serde::Serialize>(
        &self,
        path: &str,
        req: &Req,
        option: RPCOption,
    ) -> anyhow::Result<reqwest::Response> {
        self.post_json_raw_with_policy(path, req, option, false)
            .await?
            .ok_or_else(|| anyhow::anyhow!("raft rpc unexpectedly reported a legacy route"))
    }

    async fn post_json_raw_allow_legacy_raft_not_found<Req: serde::Serialize>(
        &self,
        path: &str,
        req: &Req,
        option: RPCOption,
    ) -> anyhow::Result<Option<reqwest::Response>> {
        self.post_json_raw_with_policy(path, req, option, true)
            .await
    }

    async fn post_json_raw_with_policy<Req: serde::Serialize>(
        &self,
        path: &str,
        req: &Req,
        option: RPCOption,
        allow_legacy_raft_not_found: bool,
    ) -> anyhow::Result<Option<reqwest::Response>> {
        let url = self.url(path);
        tracing::trace!(
            target = "xp::raft::network_http",
            target_id = self.target,
            url = %url,
            timeout_ms = option.hard_ttl().as_millis(),
            "raft rpc send"
        );

        let resp = if let Some(mesh_auth) = &self.mesh_auth {
            let body = serde_json::to_vec(req).context("serialize raft rpc")?;
            let target = mesh_target_for_raft(&mesh_auth.store, self.target).await?;
            let request_id = ulid::Ulid::new().to_string();
            let request = MeshRequest {
                method: reqwest::Method::POST,
                path_and_query: path.to_string(),
                content_type: Some("application/json".to_string()),
                body: body.clone(),
                total_budget: option.hard_ttl(),
                // Raft RPCs are protocol-idempotent. The same request id is preserved
                // across the Mesh/public attempt inside this call.
                allow_ambiguous_fallback: true,
                request_id: request_id.clone(),
                route: InternalRoute::MeshV2,
                cluster_id: mesh_auth.cluster_id.clone(),
                sender_id: mesh_auth.sender_id.clone(),
                updates_active_path: true,
            };
            let result = if allow_legacy_raft_not_found {
                self.client
                    .send_raft_rpc_request_allowing_legacy_not_found(
                        &target,
                        request,
                        &mesh_auth.cluster_ca_key_pem,
                        &mesh_auth.cluster_ca_cert_pem,
                    )
                    .await
                    .map(|response| match response {
                        PeerRequestResponse::Verified(response) => Some(response),
                        PeerRequestResponse::PredecessorNotFound => None,
                    })
            } else {
                self.client
                    .send_peer_request(
                        &target,
                        request,
                        &mesh_auth.cluster_ca_key_pem,
                        &mesh_auth.cluster_ca_cert_pem,
                    )
                    .await
                    .map(Some)
            };
            match result {
                Ok(Some(response)) => response,
                Ok(None) => return Ok(None),
                Err(MeshRequestError::CircuitOpen { .. }) => {
                    let uri = path.parse::<Uri>().context("parse Raft request URI")?;
                    let mut headers = HeaderMap::new();
                    headers.insert("content-type", "application/json".parse()?);
                    headers.insert("content-length", body.len().to_string().parse()?);
                    let context = crate::internal_auth::RequestContext::now(
                        InternalRoute::MeshV2,
                        mesh_auth.cluster_id.clone(),
                        mesh_auth.sender_id.clone(),
                        target.node_id.clone(),
                        request_id,
                    );
                    crate::internal_auth::sign_request_v2(
                        &mesh_auth.cluster_ca_key_pem,
                        &mesh_auth.cluster_ca_cert_pem,
                        &reqwest::Method::POST,
                        &uri,
                        Some("application/json"),
                        &body,
                        &context,
                        &mut headers,
                    )
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                    let mut request = self
                        .client
                        .direct()
                        .post(url.clone())
                        .timeout(option.hard_ttl())
                        .body(body);
                    for (name, value) in &headers {
                        request = request.header(name, value);
                    }
                    let response = request
                        .send()
                        .await
                        .context("Raft direct recovery request")?;
                    if allow_legacy_raft_not_found && legacy_raft_route_not_found(&response) {
                        return Ok(None);
                    }
                    response
                }
                Err(error) => return Err(anyhow::anyhow!(error.to_string())),
            }
        } else {
            let resp = self
                .client
                .direct()
                .post(url.clone())
                .timeout(option.hard_ttl())
                .json(req)
                .send()
                .await?;
            if allow_legacy_raft_not_found && legacy_raft_route_not_found(&resp) {
                return Ok(None);
            }
            resp
        };
        tracing::trace!(
            target = "xp::raft::network_http",
            target_id = self.target,
            url = %url,
            status = %resp.status(),
            "raft rpc response"
        );
        Ok(Some(resp))
    }

    async fn pre_vote(
        &self,
        rpc: &VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        let path = "/raft/pre-vote";
        let response = self
            .post_json_raw_allow_legacy_raft_not_found(path, rpc, option)
            .await
            .map_err(|e| {
                tracing::warn!(
                    target = "xp::raft::network_http",
                    target_id = self.target,
                    url = %self.url(path),
                    error = %e,
                    "raft pre-vote rpc unreachable"
                );
                RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
            })?;
        let Some(response) = response else {
            tracing::debug!(
                target = "xp::raft::network_http",
                target_id = self.target,
                "raft peer does not implement pre-vote; granting for rolling-upgrade compatibility"
            );
            return Ok(VoteResponse::new(rpc.vote, None, true));
        };
        let result: Result<VoteResponse<TypeConfig>, RaftError<TypeConfig>> = response
            .error_for_status()
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
            })?
            .json()
            .await
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
            })?;
        result
            .decompose_infallible()
            .map_err(|fatal| RPCError::Unreachable(Unreachable::new(&fatal)))
    }
}

async fn mesh_target_for_raft(
    store: &Arc<Mutex<JsonSnapshotStore>>,
    target_raft_id: NodeId,
) -> anyhow::Result<MeshPeerTarget> {
    let store = store.lock().await;
    // Raft membership owns the target identity. Never infer it from a URL: stale local state can
    // retain an old node row with the same endpoint, and signing with that row would be rejected
    // by the current peer before it can emit an acknowledgement.
    let peer = store.list_nodes().into_iter().find(|node| {
        crate::raft::types::raft_node_id_from_ulid(&node.node_id)
            .is_ok_and(|node_id| node_id == target_raft_id)
    });
    let peer = peer.ok_or_else(|| {
        anyhow::anyhow!(
            "raft target {target_raft_id} is missing from the local node registry; refusing to send"
        )
    })?;
    Ok(peer_target_from_node(&peer, &store.list_endpoints()))
}

impl RaftNetworkFactory<TypeConfig> for HttpNetworkFactory {
    type Network = HttpNetworkV2;

    async fn new_client(&mut self, target: NodeId, node: &NodeMeta) -> Self::Network {
        HttpNetworkV2 {
            inner: Adapter::new(HttpNetwork {
                target,
                target_node: node.clone(),
                base: node.raft_endpoint.clone(),
                client: self.client.clone(),
                mesh_auth: self.mesh_auth.clone(),
            }),
        }
    }
}

pub struct HttpNetworkV2 {
    inner: Adapter<TypeConfig, HttpNetwork, std::io::Cursor<Vec<u8>>>,
}

impl RaftNetworkV2<TypeConfig> for HttpNetworkV2 {
    type SnapshotData = std::io::Cursor<Vec<u8>>;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<openraft::raft::AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        RaftNetworkV2::append_entries(&mut self.inner, rpc, option).await
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        RaftNetworkV2::vote(&mut self.inner, rpc, option).await
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        self.inner.inner().pre_vote(&rpc, option).await
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfig>,
        snapshot: SnapshotOf<TypeConfig, Self::SnapshotData>,
        cancel: impl Future<Output = ReplicationClosed> + openraft::OptionalSend + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        RaftNetworkV2::full_snapshot(&mut self.inner, vote, snapshot, cancel, option).await
    }

    async fn transfer_leader(
        &mut self,
        rpc: TransferLeaderRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<TypeConfig>, RPCError<TypeConfig>> {
        RaftNetworkV2::transfer_leader(&mut self.inner, rpc, option).await
    }

    fn backoff(&self) -> Option<Backoff> {
        RaftNetworkV2::backoff(&self.inner)
    }
}

impl LegacyRaftNetwork<TypeConfig> for HttpNetwork {
    fn backoff(&self) -> Backoff {
        unreachable_backoff()
    }

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<TypeConfig>, RPCError<TypeConfig, RaftError<TypeConfig>>>
    {
        self.post_raft_result("/raft/append", &rpc, option).await
    }

    async fn install_snapshot(
        &mut self,
        mut rpc: InstallSnapshotRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<TypeConfig>,
        RPCError<TypeConfig, RaftError<TypeConfig, InstallSnapshotError>>,
    > {
        normalize_legacy_snapshot_request(&mut rpc);
        self.post_raft_result("/raft/snapshot", &rpc, option).await
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig, RaftError<TypeConfig>>> {
        self.post_raft_result("/raft/vote", &rpc, option).await
    }

    async fn transfer_leader(
        &mut self,
        rpc: TransferLeaderRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<TypeConfig>, RPCError<TypeConfig>> {
        let path = "/raft/transfer-leader";
        let response = self
            .post_json_raw_allow_legacy_raft_not_found(path, &rpc, option)
            .await
            .map_err(|e| {
                tracing::warn!(
                    target = "xp::raft::network_http",
                    target_id = self.target,
                    url = %self.url(path),
                    error = %e,
                    "raft transfer-leader rpc unreachable"
                );
                RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
            })?;
        let Some(response) = response else {
            return Err(RPCError::Unreachable(Unreachable::new(
                &std::io::Error::other("raft peer does not implement transfer-leader"),
            )));
        };
        let result: Result<TransferLeaderResponse<TypeConfig>, RaftError<TypeConfig>> = response
            .error_for_status()
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
            })?
            .json()
            .await
            .map_err(|e| {
                RPCError::Unreachable(Unreachable::new(&std::io::Error::other(e.to_string())))
            })?;
        result
            .decompose_infallible()
            .map_err(|fatal| RPCError::Unreachable(Unreachable::new(&fatal)))
    }
}

fn normalize_legacy_snapshot_request(rpc: &mut InstallSnapshotRequest<TypeConfig>) {
    rpc.meta.snapshot_id =
        crate::raft::types::snapshot_id_for_log_id(rpc.meta.last_log_id.as_ref());
}

fn legacy_raft_route_not_found(response: &reqwest::Response) -> bool {
    response.status() == reqwest::StatusCode::NOT_FOUND
        && !response
            .headers()
            .contains_key(crate::internal_auth::INTERNAL_ACK_HEADER)
}

/// An unreachable voter must not be retried at the default 500 ms cadence forever. Start at two
/// seconds and cap at one minute so a dead peer costs an idle healthy node almost no work.
fn unreachable_backoff() -> Backoff {
    Backoff::new(std::iter::successors(
        Some(std::time::Duration::from_secs(2)),
        |delay| Some((*delay * 2).min(std::time::Duration::from_secs(60))),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{Node, NodeQuotaReset},
        raft::types::{LogId, SnapshotMeta, StoredMembership, Vote, raft_node_id_from_ulid},
        state::{JsonSnapshotStore, StoreInit},
    };
    use openraft::vote::RaftLeaderId as _;

    #[test]
    fn build_mtls_network_factory_succeeds() {
        let cluster_id = "01JTESTCLUSTERID00000000000000";
        let node_id = "01JTESTNODEID0000000000000000";

        let ca = crate::cluster_identity::generate_cluster_ca(cluster_id).expect("cluster ca");
        let csr =
            crate::cluster_identity::generate_node_keypair_and_csr(node_id).expect("node csr");
        let cert = crate::cluster_identity::sign_node_csr(cluster_id, &ca.key_pem, &csr.csr_pem)
            .expect("sign node csr");

        let _factory =
            HttpNetworkFactory::try_new_mtls(&ca.cert_pem, &cert, &csr.key_pem).expect("mtls");
    }

    #[tokio::test]
    async fn raft_mesh_target_uses_membership_target_id_when_urls_are_duplicated() {
        let temp = tempfile::tempdir().expect("temporary data directory");
        let current_id = xp_test_fixtures::identifier_ulid_c();
        let mut store = JsonSnapshotStore::load_or_init(StoreInit {
            data_dir: temp.path().to_path_buf(),
            bootstrap_node_id: Some(xp_test_fixtures::identifier_ulid_a().to_owned()),
            bootstrap_node_name: xp_test_fixtures::primary_node_name().to_owned(),
            bootstrap_access_host: xp_test_fixtures::primary_host().to_owned(),
            bootstrap_api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
        })
        .expect("initialize state store");
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_b().to_owned(),
                node_name: xp_test_fixtures::secondary_node_name().to_owned(),
                access_host: xp_test_fixtures::secondary_host().to_owned(),
                api_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .expect("insert stale node");
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_c().to_owned(),
                node_name: xp_test_fixtures::secondary_node_name().to_owned(),
                access_host: xp_test_fixtures::secondary_host().to_owned(),
                api_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .expect("insert current node");
        let store = Arc::new(Mutex::new(store));
        let target = mesh_target_for_raft(
            &store,
            raft_node_id_from_ulid(current_id).expect("current raft id"),
        )
        .await
        .expect("current membership target must resolve");

        assert_eq!(
            raft_node_id_from_ulid(&target.node_id).expect("target node id"),
            raft_node_id_from_ulid(current_id).expect("current raft id"),
            "Raft target resolution must not select a stale node sharing the URL"
        );
    }

    #[tokio::test]
    async fn raft_mesh_target_does_not_fall_back_to_stale_url_match() {
        let temp = tempfile::tempdir().expect("temporary data directory");
        let mut store = JsonSnapshotStore::load_or_init(StoreInit {
            data_dir: temp.path().to_path_buf(),
            bootstrap_node_id: Some(xp_test_fixtures::identifier_ulid_a().to_owned()),
            bootstrap_node_name: xp_test_fixtures::primary_node_name().to_owned(),
            bootstrap_access_host: xp_test_fixtures::primary_host().to_owned(),
            bootstrap_api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
        })
        .expect("initialize state store");
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_b().to_owned(),
                node_name: xp_test_fixtures::secondary_node_name().to_owned(),
                access_host: xp_test_fixtures::secondary_host().to_owned(),
                api_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            })
            .expect("insert stale node");
        let store = Arc::new(Mutex::new(store));
        let target = mesh_target_for_raft(
            &store,
            raft_node_id_from_ulid(xp_test_fixtures::identifier_ulid_c()).expect("target raft id"),
        )
        .await
        .expect_err("unknown membership target must not produce a sendable peer");

        assert!(
            target
                .to_string()
                .contains("missing from the local node registry")
        );
    }

    #[test]
    fn unreachable_backoff_starts_slow_and_caps_at_one_minute() {
        let mut backoff = unreachable_backoff();
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(2)));
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(4)));
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(8)));
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(16)));
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(32)));
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(60)));
        assert_eq!(backoff.next(), Some(std::time::Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn pre_vote_treats_missing_legacy_route_as_grant() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new())
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        let mut factory = HttpNetworkFactory::new();
        let node = NodeMeta {
            name: "legacy-peer".to_owned(),
            api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
            raft_endpoint: format!("http://{addr}"),
        };
        let mut client = factory.new_client(2, &node).await;
        let vote = Vote::new(2, 2);
        let response = RaftNetworkV2::pre_vote(
            &mut client,
            VoteRequest::new(vote, None),
            RPCOption::new(std::time::Duration::from_secs(2)),
        )
        .await
        .expect("a 0.9 peer without the pre-vote route grants for rolling upgrades");
        assert!(response.vote_granted);
        assert_eq!(response.vote, vote);
        let _ = shutdown_tx.send(());
        join.await.unwrap();
    }

    #[tokio::test]
    async fn pre_vote_rejects_signed_404() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let app = axum::Router::new().fallback(|| async {
                (
                    axum::http::StatusCode::NOT_FOUND,
                    [(crate::internal_auth::INTERNAL_ACK_HEADER, "signed-ack")],
                )
            });
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        let mut factory = HttpNetworkFactory::new();
        let node = NodeMeta {
            name: "signed-404-peer".to_owned(),
            api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
            raft_endpoint: format!("http://{addr}"),
        };
        let mut client = factory.new_client(2, &node).await;
        let error = RaftNetworkV2::pre_vote(
            &mut client,
            VoteRequest::new(Vote::new(2, 2), None),
            RPCOption::new(std::time::Duration::from_secs(2)),
        )
        .await
        .expect_err("a signed 404 must not synthesize a Pre-Vote grant");
        assert!(matches!(error, RPCError::Unreachable(_)));
        let _ = shutdown_tx.send(());
        join.await.unwrap();
    }

    #[tokio::test]
    async fn pre_vote_circuit_open_direct_recovery_grants_unsigned_legacy_404() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new())
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        let node_id = xp_test_fixtures::identifier_ulid_a();
        let node_meta = NodeMeta {
            name: xp_test_fixtures::primary_node_name().to_owned(),
            api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
            raft_endpoint: format!("http://{addr}"),
        };
        let temp = tempfile::tempdir().expect("temporary data directory");
        let store = JsonSnapshotStore::load_or_init(StoreInit {
            data_dir: temp.path().to_path_buf(),
            bootstrap_node_id: Some(xp_test_fixtures::identifier_ulid_a().to_owned()),
            bootstrap_node_name: xp_test_fixtures::primary_node_name().to_owned(),
            bootstrap_access_host: xp_test_fixtures::primary_host().to_owned(),
            bootstrap_api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
        })
        .expect("initialize state store");
        let ca =
            crate::cluster_identity::generate_cluster_ca(xp_test_fixtures::primary_cluster_id())
                .expect("cluster ca");
        let mesh_client = crate::control_plane_mesh::build_unauthenticated_mesh_http_client()
            .expect("mesh http client");
        mesh_client.open_public_circuit_for_test(node_id).await;
        let mut factory = HttpNetworkFactory {
            client: mesh_client,
            mesh_auth: Some(RaftMeshAuth {
                cluster_id: xp_test_fixtures::primary_cluster_id().to_owned(),
                sender_id: xp_test_fixtures::primary_node_id().to_owned(),
                cluster_ca_key_pem: ca.key_pem,
                cluster_ca_cert_pem: ca.cert_pem,
                store: Arc::new(Mutex::new(store)),
            }),
        };
        let target = raft_node_id_from_ulid(node_id).expect("target raft id");
        let mut client = factory.new_client(target, &node_meta).await;
        let response = RaftNetworkV2::pre_vote(
            &mut client,
            VoteRequest::new(Vote::new(2, 2), None),
            RPCOption::new(std::time::Duration::from_secs(2)),
        )
        .await
        .expect("circuit-open direct recovery must honor unsigned legacy 404");
        assert!(response.vote_granted);
        let _ = shutdown_tx.send(());
        join.await.unwrap();
    }

    #[tokio::test]
    async fn pre_vote_transport_failure_is_unreachable_not_grant() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Keep the listener bound but never accept: the request must fail through the hard
        // timeout instead of racing another test for a released port.
        let mut factory = HttpNetworkFactory::new();
        let node = NodeMeta {
            name: "unreachable-peer".to_owned(),
            api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
            raft_endpoint: format!("http://{addr}"),
        };
        let mut client = factory.new_client(2, &node).await;
        let error = RaftNetworkV2::pre_vote(
            &mut client,
            VoteRequest::new(Vote::new(2, 2), None),
            RPCOption::new(std::time::Duration::from_millis(500)),
        )
        .await
        .expect_err("an unreachable peer must not synthesize a Pre-Vote grant");
        assert!(matches!(error, RPCError::Unreachable(_)));
        drop(listener);
    }

    #[tokio::test]
    async fn transfer_leader_treats_missing_legacy_route_as_unreachable() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new())
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        let mut factory = HttpNetworkFactory::new();
        let node = NodeMeta {
            name: "legacy-peer".to_owned(),
            api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
            raft_endpoint: format!("http://{addr}"),
        };
        let mut client = factory.new_client(2, &node).await;
        let error = RaftNetworkV2::transfer_leader(
            &mut client,
            TransferLeaderRequest::new(Vote::new_committed(1, 1), 2, None),
            RPCOption::new(std::time::Duration::from_secs(2)),
        )
        .await
        .expect_err("a 0.9 peer without transfer-leader falls back to lease expiry");
        assert!(matches!(error, RPCError::Unreachable(_)));
        let _ = shutdown_tx.send(());
        join.await.unwrap();
    }

    #[test]
    fn legacy_snapshot_request_uses_derived_payload_identity() {
        let meta = openraft_legacy::network_v1::SnapshotMeta::<TypeConfig>::new(
            SnapshotMeta {
                last_log_id: Some(LogId::new(
                    openraft::impls::leader_id_adv::LeaderId::new(1, 1),
                    7,
                )),
                last_membership: StoredMembership::default(),
            },
            "7-123-456".to_string(),
        );
        let mut rpc = InstallSnapshotRequest::<TypeConfig> {
            vote: Vote::new_committed(1, 1),
            meta,
            offset: 0,
            data: vec![],
            done: true,
        };
        normalize_legacy_snapshot_request(&mut rpc);
        assert_eq!(rpc.meta.snapshot_id, "snapshot-7");
    }
}

#[cfg(test)]
mod transport_reuse_tests;
