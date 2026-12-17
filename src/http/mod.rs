use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, FromRequest, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, patch, post, put},
};
use chrono::{DateTime, SecondsFormat, Timelike as _, Utc};
use futures_util::{Stream, StreamExt as _, future::join_all, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    convert::Infallible,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Instant as StdInstant,
};
use tokio::{
    sync::{Mutex, Semaphore, mpsc},
    time::Duration,
};
mod api_error;
mod embedded_ui;
mod endpoint_requests;
pub(crate) mod mesh;
mod metrics_publication;
mod mihomo_import_api;
mod mihomo_resource_route;
mod node_delete;
mod node_rejoin;
mod raft_admin;
mod raft_write_error;
mod resource_alerts;
mod resource_history_capacity;
mod resource_mesh_error;
mod resource_monitoring;
mod stale_learner_retirement;
mod status_events;
mod tcp_connection_compact;
mod tcp_connection_peer;
mod tcp_connections;
mod unreachable_voter_eviction;
use crate::{
    admin_token::{AdminTokenHash, AdminTokenVerifier, AdminTokenVerifyError},
    cloudflared_supervisor::CloudflaredHealthHandle,
    cluster_identity::JoinToken,
    cluster_metadata::ClusterMetadata,
    config::Config,
    control_plane_mesh::{
        MeshAwareHttpClient, MeshPeerTarget, MeshRequest, build_mesh_http_client,
    },
    cycle::{CycleTimeZone, current_cycle_window_at},
    domain::{
        Endpoint, EndpointKind, Node, NodeQuotaReset, QuotaResetSource, RealityDomain, User,
        UserNodeQuota, UserQuotaReset,
    },
    inbound_ip_usage::{
        InboundIpUsageListItem as IpListEntry, InboundIpUsageMembershipView,
        InboundIpUsageSeriesPoint as UniqueIpPoint, InboundIpUsageTimelineLane as TimelineLane,
        InboundIpUsageWarning as IpUsageWarning, InboundIpUsageWindow as IpUsageWindow,
        InboundIpUsageWindowView as IpUsageReport, build_warnings, build_window_view,
        scrub_geo_fields,
    },
    internal_auth,
    internal_idempotency::{
        BeginResult as IdempotencyBegin, IdempotencyRequest, InternalIdempotencyLedger,
        StoredResult,
    },
    ip_geo_db::{COUNTRY_IS_ORIGIN, GeoDbUpdateHandle, IpGeoSource},
    managed_default_endpoints::{
        DEFAULT_VLESS_FINGERPRINT, DefaultVlessEndpointSpec, build_managed_default_vless_endpoint,
    },
    mesh_telemetry::{
        BreakerState, MeshQuality, MeshTelemetryHandle, TelemetryPath, availability_for,
        latency_percentiles_for, mesh_transport_counts_for, mesh_transport_health_for,
        quality_for_peer,
    },
    mihomo_policy::{self, MihomoResourcePolicy, PolicySnapshot},
    mihomo_redact, mihomo_resources,
    node_egress_probe::{NodeEgressProbeHandle, is_node_egress_probe_stale},
    node_history::{
        NodeHistoryHandle, NodeHistorySnapshot, TrafficReport, TrafficWindow,
        UserTrafficNodeOption, merge_traffic_reports,
    },
    node_runtime::{
        ComponentRuntimeStatus, IngressRuntimeSnapshot, LocalNodeRuntimeSnapshot, NodeRuntimeEvent,
        NodeRuntimeHandle, NodeRuntimeHistorySlot, NodeRuntimeSummary, RuntimeComponent,
        RuntimeStatus, RuntimeSummaryStatus,
    },
    protocol::{
        RealityServerNamesSource, VlessRealityVisionTcpEndpointMeta, normalize_accepted_authorities,
    },
    raft::{
        app::RaftFacade,
        types::{
            ClientResponse as RaftClientResponse, NodeId as RaftNodeId, NodeMeta as RaftNodeMeta,
            raft_node_id_from_ulid,
        },
    },
    reconcile::ReconcileHandle,
    resource_monitoring::{ManagedRuntimeTargets, ResourceMonitorHandle},
    state::{
        DesiredStateCommand, JsonSnapshotStore, NodeEgressProbeState, NodeSubscriptionRegion,
        StoreError,
        history_repository::{HistoryStorage, replica::RepositoryReplicaRuntime},
    },
    subscription,
    upgrade_job::{
        UpgradeJobStatus, UpgradeStartError, UpgradeSupport, read_reconciled_status, start_upgrade,
        support_status,
    },
    xray_supervisor::{XrayHealthHandle, XrayHealthSnapshot, XrayStatus},
};
use mesh::{
    MeshCapabilityProbeResponse, admin_get_mesh_status, admin_internal_mesh_health,
    admin_internal_mesh_preflight, admin_internal_raft_client_write, admin_internal_reverse_probe,
    admin_internal_reverse_relay, admin_run_mesh_probes, admin_update_mesh_config,
    send_mesh_internal_capability_read, send_mesh_internal_read, send_mesh_internal_request,
    send_mesh_internal_stream_read, spawn_mesh_probe_worker, spawn_mesh_public_probe_worker,
    spawn_reverse_assignment_worker, spawn_reverse_link_probe_worker,
};
use mihomo_import_api::admin_preview_user_mihomo_import;
use node_delete::AdminNodeDeletePreviewEndpoint;
pub(super) use raft_admin::{
    ClusterInfoResponse, admin_internal_raft_elect, build_cluster_info_response, cluster_info,
};
use raft_write_error::map_raft_write_error;
use resource_alerts::admin_get_alerts_response;
use resource_monitoring::{
    admin_get_node_resources, admin_get_node_resources_history, admin_get_node_resources_recent,
    admin_get_resource_policy, admin_internal_get_local_node_resources,
    admin_internal_get_local_node_resources_history,
    admin_internal_get_local_node_resources_recent, admin_list_nodes_resources,
    admin_put_resource_policy,
};
use status_events::StatusEventsHub;
mod bounded_json;
mod browser_cors;
mod capabilities;
mod console_runtime_policy;
mod endpoint_create;
mod history_repository;
mod hysteria2_downgrade;
mod hysteria2_tls;
mod join_capability;
mod join_protocol;
mod membership_restore;
mod node_capability_report;
mod node_metadata;
mod node_versions;
mod service_monitors;
mod version_check;
mod web_assets;
use endpoint_create::{
    admin_create_endpoint, admin_internal_endpoint_mutation, admin_patch_endpoint,
};
use endpoint_requests::{CreateEndpointRequest, PatchEndpointRequest, deserialize_optional_string};
use version_check::{VersionCheckCache, api_version_check};
use {browser_cors::browser_cors, capabilities::api_capabilities};
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub store: Arc<Mutex<JsonSnapshotStore>>,
    pub(crate) repository_replica: Arc<Mutex<RepositoryReplicaRuntime>>,
    pub(crate) repository_query_gate: Arc<Semaphore>,
    pub(crate) repository_summary_gate: Arc<Semaphore>,
    pub reconcile: ReconcileHandle,
    pub xray_health: XrayHealthHandle,
    pub cloudflared_health: CloudflaredHealthHandle,
    pub node_runtime: NodeRuntimeHandle,
    pub node_history: NodeHistoryHandle,
    pub endpoint_probe: crate::endpoint_probe::EndpointProbeHandle,
    pub uptime: crate::uptime_runtime::UptimeHandle,
    pub node_egress_probe: NodeEgressProbeHandle,
    pub resource_monitoring: ResourceMonitorHandle,
    pub cluster: Arc<ClusterMetadata>,
    pub cluster_ca_pem: Arc<String>,
    pub cluster_ca_key_pem: Arc<Option<String>>,
    pub mihomo_resource_directory: Arc<mihomo_resources::ResourceDirectoryCache>,
    pub mihomo_resource_policy: Arc<MihomoResourcePolicy>,
    pub raft: Arc<dyn RaftFacade>,
    pub raft_rpc: Option<openraft::Raft<crate::raft::types::TypeConfig>>,
    pub geo_db_update: GeoDbUpdateHandle,
    pub version_check_cache: Arc<Mutex<VersionCheckCache>>,
    pub ops_github_repo: Arc<String>,
    pub ops_github_api_base_url: Arc<String>,
    pub ops_github_client: reqwest::Client,
    pub mesh_client: MeshAwareHttpClient,
    pub mesh_telemetry: MeshTelemetryHandle,
    status_events: StatusEventsHub,
    pub reverse_relay: crate::reverse_relay::ReverseRelayRuntime,
    pub internal_idempotency: InternalIdempotencyLedger,
    pub admin_token_verifier: AdminTokenVerifier,
}
#[derive(Debug)]
pub struct ApiError {
    code: &'static str,
    message: String,
    status: StatusCode,
    details: Map<String, Value>,
}
impl ApiError {
    fn new(code: &'static str, status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status,
            details: Map::new(),
        }
    }
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("invalid_request", StatusCode::BAD_REQUEST, message)
    }
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new("request_too_large", StatusCode::PAYLOAD_TOO_LARGE, message)
    }
    pub fn unprocessable_entity(message: impl Into<String>) -> Self {
        Self::new("invalid_request", StatusCode::UNPROCESSABLE_ENTITY, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", StatusCode::NOT_FOUND, message)
    }
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new("unauthorized", StatusCode::UNAUTHORIZED, message)
    }
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new("not_implemented", StatusCode::NOT_IMPLEMENTED, message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new("conflict", StatusCode::CONFLICT, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", StatusCode::INTERNAL_SERVER_ERROR, message)
    }
    pub fn gateway_timeout(message: impl Into<String>) -> Self {
        Self::new("timeout", StatusCode::GATEWAY_TIMEOUT, message)
    }
    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::new("auth_busy", StatusCode::TOO_MANY_REQUESTS, message)
    }
}
impl From<StoreError> for ApiError {
    fn from(value: StoreError) -> Self {
        match value {
            StoreError::Domain(domain) => match domain {
                crate::domain::DomainError::MissingUser { .. }
                | crate::domain::DomainError::MissingNode { .. }
                | crate::domain::DomainError::MissingEndpoint { .. }
                | crate::domain::DomainError::MissingServiceMonitor { .. }
                | crate::domain::DomainError::RealityDomainNotFound { .. } => {
                    ApiError::not_found(domain.to_string())
                }
                crate::domain::DomainError::RealityDomainNameConflict { .. }
                | crate::domain::DomainError::NodeInUse { .. } => {
                    ApiError::conflict(domain.to_string())
                }
                crate::domain::DomainError::NodeEndpointSetChanged { .. }
                | crate::domain::DomainError::NodeLifecycleOperationActive { .. }
                | crate::domain::DomainError::EndpointChanged { .. }
                | crate::domain::DomainError::EndpointPortConflict { .. }
                | crate::domain::DomainError::ServiceMonitorExists { .. }
                | crate::domain::DomainError::ServiceMonitorChanged { .. } => {
                    ApiError::conflict(domain.to_string())
                }
                _ => ApiError::invalid_request(domain.to_string()),
            },
            StoreError::SchemaVersionMismatch { .. } => ApiError::internal(value.to_string()),
            StoreError::Migration { .. } => ApiError::internal(value.to_string()),
            StoreError::InvalidJoinSession { .. }
            | StoreError::InvalidMembershipOperation { .. } => {
                ApiError::conflict(value.to_string())
            }
            StoreError::InvalidHysteria2Meta { .. } => ApiError::invalid_request(value.to_string()),
            StoreError::ResourcePolicyConflict { current_revision } => {
                let mut error = ApiError::new(
                    "revision_conflict",
                    StatusCode::CONFLICT,
                    "resource policy revision is stale",
                );
                error.details.insert(
                    "current_revision".to_string(),
                    serde_json::json!(current_revision),
                );
                error
            }
            StoreError::ResourcePolicyInvalid { message } => ApiError::invalid_request(message),
            StoreError::Io(_) | StoreError::SerdeJson(_) => ApiError::internal(value.to_string()),
        }
    }
}
pub struct ApiJson<T>(pub T);
impl<S, T> FromRequest<S> for ApiJson<T>
where
    axum::Json<T>: FromRequest<S>,
    <axum::Json<T> as FromRequest<S>>::Rejection: std::fmt::Display,
    S: Send + Sync,
{
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = axum::Json::<T>::from_request(req, state)
            .await
            .map_err(|e| ApiError::invalid_request(e.to_string()))?;
        Ok(Self(value))
    }
}
#[derive(Serialize)]
struct Items<T> {
    items: Vec<T>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum EndpointProbeStatus {
    Missing,
    Up,
    Degraded,
    Down,
}
#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeSlot {
    hour: String,
    status: EndpointProbeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms_p50: Option<u32>,
}
#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_latency_ms_p50: Option<u32>,
    slots: Vec<AdminEndpointProbeSlot>,
}
#[derive(Debug, Clone, Serialize)]
struct AdminEndpointWithProbe {
    #[serde(flatten)]
    endpoint: Endpoint,
    probe: AdminEndpointProbeSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminEndpointCanaryProbeNode {
    node_id: String,
    ok: bool,
    status: Option<u16>,
    latency_ms: u32,
    error: Option<String>,
    checked_at: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointCanaryProbeResponse {
    endpoint_id: String,
    url: String,
    nodes: Vec<AdminEndpointCanaryProbeNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminInternalEndpointCanaryProbeRequest {
    endpoint_id: String,
    url: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeHistoryNode {
    node_id: String,
    ok: bool,
    skipped: bool,
    checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    config_hash: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeHistorySlot {
    hour: String,
    status: EndpointProbeStatus,
    participating_nodes: usize,
    ok_count: usize,
    sample_count: usize,
    skipped_count: usize,
    tested_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms_p50: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms_p95: Option<u32>,
    by_node: Vec<AdminEndpointProbeHistoryNode>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeHistoryResponse {
    endpoint_id: String,
    participating_nodes: usize,
    // Compatibility alias for one release while the web UI migrates.
    expected_nodes: usize,
    slots: Vec<AdminEndpointProbeHistorySlot>,
}

#[derive(Debug, Deserialize)]
struct EndpointProbeHistoryQuery {
    hours: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminInternalEndpointProbeRunRequest {
    run_id: String,
    hour: String,
    config_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminInternalEndpointProbeRunResponse {
    accepted: bool,
    already_running: bool,
    run_id: String,
    hour: String,
}

#[derive(Debug, Serialize)]
struct AdminEndpointProbeRunNode {
    node_id: String,
    accepted: bool,
    already_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct AdminEndpointProbeRunResponse {
    run_id: String,
    hour: String,
    config_hash: String,
    nodes: Vec<AdminEndpointProbeRunNode>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AdminEndpointProbeRunProgressStatus {
    Running,
    Finished,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminEndpointProbeRunProgress {
    run_id: String,
    hour: String,
    config_hash: String,
    status: AdminEndpointProbeRunProgressStatus,
    endpoints_total: usize,
    endpoints_done: usize,
    started_at: String,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminInternalEndpointProbeRunStatusResponse {
    requested_run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested: Option<AdminEndpointProbeRunProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<AdminEndpointProbeRunProgress>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum AdminEndpointProbeRunNodeStatus {
    Running,
    Finished,
    Failed,
    Busy,
    NotFound,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum AdminEndpointProbeRunOverallStatus {
    Running,
    Finished,
    Failed,
    NotFound,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunStatusNode {
    node_id: String,
    status: AdminEndpointProbeRunNodeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<AdminEndpointProbeRunProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<AdminEndpointProbeRunProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunStatusResponse {
    run_id: String,
    status: AdminEndpointProbeRunOverallStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    hour: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_hash: Option<String>,
    nodes: Vec<AdminEndpointProbeRunStatusNode>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunSseHello {
    run_id: String,
    connected_at: String,
    nodes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunSseNodeProgress {
    node_id: String,
    progress: AdminEndpointProbeRunProgress,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunSseEndpointSample {
    node_id: String,
    run_id: String,
    hour: String,
    sample: crate::state::EndpointProbeAppendSample,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunSseNodeError {
    node_id: String,
    run_id: String,
    error: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunSseLagged {
    node_id: String,
    run_id: String,
    missed: u64,
}

#[derive(Debug, Clone, Serialize)]
struct AdminEndpointProbeRunSseNotFound {
    node_id: String,
    run_id: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminStatusEventsHello {
    node_id: String,
    connected_at: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminStatusHealthSnapshot {
    status: &'static str,
}

#[derive(Debug, Serialize)]
struct AdminStatusSnapshot {
    emitted_at: String,
    health: AdminStatusHealthSnapshot,
    cluster_info: ClusterInfoResponse,
    nodes_runtime: AdminNodesRuntimeResponse,
    alerts: AlertsResponse,
    upgrade: AdminUpgradeStatusResponse,
    mesh_revision: u64,
}

#[derive(Debug, Clone, Serialize)]
struct AdminStatusSnapshotError {
    message: String,
}

#[derive(Deserialize)]
struct CreateJoinTokenRequest {
    ttl_seconds: i64,
}

#[derive(Serialize)]
struct CreateJoinTokenResponse {
    join_token: String,
}

#[derive(Deserialize)]
struct ClusterJoinRequest {
    join_token: String,
    node_name: String,
    #[serde(alias = "public_domain")]
    access_host: String,
    api_base_url: String,
    csr_pem: String,
    #[serde(default)]
    xmux_settings_v1: bool,
}

#[derive(Serialize)]
struct ClusterJoinResponse {
    node_id: String,
    leader_node_id: String,
    bootstrap_sender_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reverse_mesh_bootstrap: Option<crate::reverse_mesh::ReverseMeshBootstrapMarker>,
    activation_deadline: String,
    signed_cert_pem: String,
    cluster_ca_pem: String,
    cluster_ca_key_pem: String,
    xp_admin_token_hash: String,
}

#[derive(Deserialize)]
struct CreateUserRequest {
    display_name: String,
    #[serde(default)]
    quota_reset: Option<UserQuotaReset>,
}

#[derive(Deserialize)]
struct PatchNodeRequest {
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    node_name: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_string",
        alias = "public_domain"
    )]
    access_host: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    api_base_url: Option<Option<String>>,
    #[serde(default)]
    quota_limit_bytes: Option<u64>,
    #[serde(default)]
    quota_reset: Option<NodeQuotaReset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminNodeEgressProbeResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    public_ipv4: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_ipv6: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_public_ip: Option<String>,
    country_code: String,
    geo_region: String,
    geo_city: String,
    geo_operator: String,
    subscription_region: NodeSubscriptionRegion,
    checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_success_at: Option<String>,
    stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminNodeResponse {
    #[serde(flatten)]
    node: Node,
    #[serde(skip_serializing_if = "Option::is_none")]
    egress_probe: Option<AdminNodeEgressProbeResponse>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminNodeDeletePreviewResponse {
    node_id: String,
    endpoints: Vec<AdminNodeDeletePreviewEndpoint>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct InternalRepairOrphanVoterRequest {
    raft_node_id: RaftNodeId,
    #[serde(default)]
    apply: bool,
    #[serde(default)]
    expected_membership: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MembershipOperationResponse {
    operation: crate::state::MembershipOperation,
}

#[derive(Debug, Clone, Serialize)]
struct InternalRepairOrphanVoterResponse {
    dry_run: bool,
    raft_node_id: RaftNodeId,
    expected_membership: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<crate::state::MembershipOperation>,
}

#[derive(Debug, Clone, Serialize)]
struct AdminNodeDeleteAcceptedResponse {
    operation_id: String,
    phase: crate::state::MembershipOperationPhase,
    status_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct DeleteNodeQuery {
    #[serde(default)]
    delete_endpoints: bool,
    #[serde(default)]
    expected_endpoint_ids: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminNodeEgressProbeRefreshResponse {
    node_id: String,
    accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    egress_probe: Option<AdminNodeEgressProbeResponse>,
}

#[derive(Clone, Serialize)]
struct AdminServiceConfigResponse {
    bind: String,
    xray_api_addr: String,
    data_dir: String,
    node_name: String,
    access_host: String,
    api_base_url: String,
    vless_https_canary_bind: String,
    vless_https_canary_acme_directory_url: String,
    vless_https_canary_status: crate::vless_https_canary::VlessHttpsCanaryStatus,
    quota_poll_interval_secs: u64,
    quota_auto_unban: bool,
    ip_geo_enabled: bool,
    ip_geo_origin: String,
    mihomo_resource_allow_private_targets: bool,
    admin_token_present: bool,
    admin_token_masked: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PutMihomoResourcePolicyRequest {
    allow_private_targets: bool,
}

#[derive(Debug, Clone, Serialize)]
struct AdminMihomoResourcePolicyResponse {
    allow_private_targets: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminNodeMihomoResourcePolicyResponse {
    node_id: String,
    deployment_default_cidrs: Vec<String>,
    override_cidrs: Option<Vec<String>>,
    effective_cidrs: Vec<String>,
    source: mihomo_policy::PolicySource,
    status: mihomo_policy::PolicyStatus,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PutNodeMihomoResourcePolicyRequest {
    override_cidrs: Vec<String>,
}

#[derive(Deserialize)]
struct PatchUserRequest {
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    display_name: Option<Option<String>>,
    #[serde(default)]
    priority_tier: Option<crate::domain::UserPriorityTier>,
    #[serde(default)]
    quota_reset: Option<UserQuotaReset>,
}

#[derive(Deserialize)]
struct PutUserAccessItemRequest {
    endpoint_id: String,
}

#[derive(Deserialize)]
struct PutUserAccessRequest {
    items: Vec<PutUserAccessItemRequest>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutUserMihomoProfileRequest {
    #[serde(default)]
    mixin_yaml: String,
    #[serde(default)]
    extra_proxies_yaml: String,
    #[serde(default)]
    extra_proxy_providers_yaml: String,
}

#[derive(Debug, Clone, Serialize)]
struct AdminUserMihomoProfileResponse {
    mixin_yaml: String,
    extra_proxies_yaml: String,
    extra_proxy_providers_yaml: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AdminMihomoRedactSourceKind {
    Text,
    Url,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminMihomoRedactRequest {
    source_kind: AdminMihomoRedactSourceKind,
    source: String,
    level: mihomo_redact::RedactionLevel,
    source_format: mihomo_redact::SourceFormat,
}

#[derive(Debug, Clone, Serialize)]
struct AdminMihomoRedactResponse {
    redacted_text: String,
}

#[derive(Debug, Serialize)]
struct AdminUpgradeStatusResponse {
    support: UpgradeSupport,
    status: UpgradeJobStatus,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminUpgradeStartRequest {
    target_tag: String,
}

impl From<crate::state::UserMihomoProfile> for AdminUserMihomoProfileResponse {
    fn from(profile: crate::state::UserMihomoProfile) -> Self {
        Self {
            mixin_yaml: profile.mixin_yaml,
            extra_proxies_yaml: profile.extra_proxies_yaml,
            extra_proxy_providers_yaml: profile.extra_proxy_providers_yaml,
        }
    }
}

#[derive(Serialize)]
struct PutUserAccessResponse {
    created: usize,
    deleted: usize,
    items: Vec<crate::state::NodeUserEndpointMembership>,
    auto_assign_endpoint_kinds: Vec<EndpointKind>,
}

#[derive(Serialize)]
struct GetUserAccessResponse {
    items: Vec<crate::state::NodeUserEndpointMembership>,
    auto_assign_endpoint_kinds: Vec<EndpointKind>,
}

#[derive(Serialize)]
struct ResetUserCredentialsResponse {
    user_id: String,
    credential_epoch: u32,
}

#[derive(Debug, Deserialize)]
struct CreateRealityDomainRequest {
    server_name: String,
    #[serde(default)]
    disabled_node_ids: BTreeSet<String>,
}

#[derive(Debug, Deserialize)]
struct PatchRealityDomainRequest {
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    disabled_node_ids: Option<BTreeSet<String>>,
}

#[derive(Debug, Deserialize)]
struct ReorderRealityDomainsRequest {
    domain_ids: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn build_router(
    config: Config,
    store: Arc<Mutex<JsonSnapshotStore>>,
    reconcile: ReconcileHandle,
    xray_health: XrayHealthHandle,
    cloudflared_health: CloudflaredHealthHandle,
    node_runtime: NodeRuntimeHandle,
    node_history: NodeHistoryHandle,
    endpoint_probe: crate::endpoint_probe::EndpointProbeHandle,
    node_egress_probe: NodeEgressProbeHandle,
    cluster: ClusterMetadata,
    cluster_ca_pem: String,
    cluster_ca_key_pem: Option<String>,
    raft: Arc<dyn RaftFacade>,
    raft_rpc: Option<openraft::Raft<crate::raft::types::TypeConfig>>,
    geo_db_update: GeoDbUpdateHandle,
) -> Router {
    let (mesh_telemetry, mesh_client) =
        mesh_handles(&config, &cluster, &reconcile, &cluster_ca_pem);
    build_router_with_mesh_telemetry(
        config,
        store,
        reconcile,
        xray_health,
        cloudflared_health,
        node_runtime,
        node_history,
        endpoint_probe,
        node_egress_probe,
        cluster,
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        raft_rpc,
        geo_db_update,
        mesh_telemetry,
        mesh_client,
    )
    .0
}

/// The Mesh transport a router needs, assembled from the local cluster material.
///
/// A test that needs the resource monitor builds the same router through
/// `build_router_with_mesh_telemetry`, so the assembly stays in one place.
fn mesh_handles(
    config: &Config,
    cluster: &ClusterMetadata,
    reconcile: &ReconcileHandle,
    cluster_ca_pem: &str,
) -> (MeshTelemetryHandle, MeshAwareHttpClient) {
    let mesh_telemetry =
        MeshTelemetryHandle::load(&config.data_dir).expect("load local mesh telemetry");
    let node_cert_pem = cluster
        .read_node_cert_pem(&config.data_dir)
        .expect("read node certificate");
    let node_key_pem = cluster
        .read_node_key_pem(&config.data_dir)
        .expect("read node private key");
    let mesh_client = build_mesh_http_client(cluster_ca_pem, &node_cert_pem, &node_key_pem)
        .expect("build Mesh transport clients")
        .with_mesh_gate(reconcile.mesh_gate())
        .with_mesh_observability(mesh_telemetry.clone());
    (mesh_telemetry, mesh_client)
}

#[allow(clippy::too_many_arguments)]
pub fn build_router_with_mesh_telemetry(
    config: Config,
    store: Arc<Mutex<JsonSnapshotStore>>,
    reconcile: ReconcileHandle,
    xray_health: XrayHealthHandle,
    cloudflared_health: CloudflaredHealthHandle,
    node_runtime: NodeRuntimeHandle,
    node_history: NodeHistoryHandle,
    endpoint_probe: crate::endpoint_probe::EndpointProbeHandle,
    node_egress_probe: NodeEgressProbeHandle,
    cluster: ClusterMetadata,
    cluster_ca_pem: String,
    cluster_ca_key_pem: Option<String>,
    raft: Arc<dyn RaftFacade>,
    raft_rpc: Option<openraft::Raft<crate::raft::types::TypeConfig>>,
    geo_db_update: GeoDbUpdateHandle,
    mesh_telemetry: MeshTelemetryHandle,
    mesh_client: MeshAwareHttpClient,
) -> (Router, ResourceMonitorHandle) {
    let mesh_client = mesh_client
        .with_mesh_gate_epoch(reconcile.mesh_gate(), reconcile.mesh_gate_epoch())
        .with_mesh_gate_lock(reconcile.mesh_gate_lock())
        .with_snapshot_install_reservation(reconcile.snapshot_installing())
        .with_mesh_epoch_barrier(reconcile.mesh_epoch_barrier());
    let cluster_id = cluster.cluster_id.clone();
    let internal_idempotency = InternalIdempotencyLedger::load(&config.data_dir)
        .expect("load local internal idempotency ledger");
    let auth_state = AdminAuthState {
        admin_token_hash: config.admin_token_hash(),
        cluster_id,
        cluster_ca_key_pem: cluster_ca_key_pem.clone(),
        cluster_ca_pem: cluster_ca_pem.clone(),
        local_node_id: cluster.node_id.clone(),
        store: store.clone(),
        bootstrap_sender_path: config
            .data_dir
            .join("cluster")
            .join("raft_bootstrap_sender"),
        verifier: AdminTokenVerifier::default(),
    };

    let ops_github_repo =
        std::env::var("XP_OPS_GITHUB_REPO").unwrap_or_else(|_| "IvanLi-CN/xp".to_string());
    let ops_github_api_base_url = std::env::var("XP_OPS_GITHUB_API_BASE_URL")
        .unwrap_or_else(|_| "https://api.github.com".to_string());
    let ops_github_client = reqwest::Client::builder()
        .user_agent(format!("xp/{}", crate::version::VERSION))
        .build()
        .expect("build reqwest client");

    let raft = crate::raft::app::PanicBoundaryRaft::wrap(raft);
    let repository_storage = HistoryStorage::open(&config.data_dir);
    let repository_replica =
        RepositoryReplicaRuntime::load(repository_storage).unwrap_or_else(|error| {
            // An empty control snapshot cannot safely describe existing SQLite history rows. Refuse
            // startup instead of serving a silently rebuilt repository that could lose tombstones or
            // advertise incomplete data as a fresh replica.
            panic!("repository replica checkpoint is unusable: {error}");
        });
    let uptime = crate::uptime_runtime::UptimeHandle::load(&config.data_dir)
        .expect("open uptime observation storage");
    let mihomo_resource_policy = Arc::new(
        MihomoResourcePolicy::load(&config.data_dir)
            .expect("parse Mihomo private CIDR deployment policy"),
    );
    let resource_monitoring = ResourceMonitorHandle::start_with_state_and_runtime_targets(
        &config.data_dir,
        cluster.node_id.clone(),
        Some(store.clone()),
        ManagedRuntimeTargets::from(&config),
    );
    // Handed back so a route test can publish a known sample instead of whatever the host read.
    let exported_monitor = resource_monitoring.clone();
    let app_state = AppState {
        config: Arc::new(config),
        store,
        repository_replica: Arc::new(Mutex::new(repository_replica)),
        repository_query_gate: Arc::new(Semaphore::new(1)),
        repository_summary_gate: Arc::new(Semaphore::new(1)),
        reconcile,
        xray_health,
        cloudflared_health,
        node_runtime,
        node_history,
        endpoint_probe,
        uptime,
        node_egress_probe,
        resource_monitoring,
        cluster: Arc::new(cluster),
        cluster_ca_pem: Arc::new(cluster_ca_pem),
        cluster_ca_key_pem: Arc::new(cluster_ca_key_pem),
        mihomo_resource_directory: Arc::new(mihomo_resources::ResourceDirectoryCache::new()),
        mihomo_resource_policy,
        raft,
        raft_rpc: raft_rpc.clone(),
        geo_db_update,
        version_check_cache: Arc::new(Mutex::new(VersionCheckCache::default())),
        ops_github_repo: Arc::new(ops_github_repo),
        ops_github_api_base_url: Arc::new(ops_github_api_base_url),
        ops_github_client,
        mesh_client,
        mesh_telemetry,
        status_events: StatusEventsHub::new(),
        reverse_relay: crate::reverse_relay::ReverseRelayRuntime::default(),
        internal_idempotency,
        admin_token_verifier: auth_state.verifier.clone(),
    };
    spawn_mesh_probe_worker(app_state.clone());
    spawn_mesh_public_probe_worker(app_state.clone());
    spawn_reverse_assignment_worker(app_state.clone());
    spawn_reverse_link_probe_worker(app_state.clone());
    history_repository::spawn_repository_replica_worker(app_state.clone());
    crate::uptime_runtime::spawn_uptime_worker(app_state.clone());
    crate::sqlite_write_probe::spawn(app_state.config.data_dir.clone());
    node_capability_report::spawn_capability_report_worker(app_state.clone());

    let admin = Router::new()
        .route(
            "/_internal/raft/client-write",
            post(admin_internal_raft_client_write),
        )
        .route("/_internal/raft/elect", post(admin_internal_raft_elect))
        .route(
            "/_internal/endpoints/mutation",
            post(admin_internal_endpoint_mutation),
        )
        .route("/_internal/capabilities", get(admin_internal_capabilities))
        .route(
            "/_internal/raft/repair-orphan-voter",
            post(admin_internal_repair_orphan_voter),
        )
        .route(
            "/_internal/raft/rejoin-node",
            post(node_rejoin::admin_internal_rejoin_node),
        )
        .route(
            "/_internal/raft/evict-unreachable-voter",
            post(unreachable_voter_eviction::admin_internal_evict_unreachable_voter),
        )
        .merge(stale_learner_retirement::router())
        .route(
            "/_internal/raft/membership-operations/{operation_id}",
            get(admin_internal_get_membership_operation),
        )
        .route(
            "/_internal/raft/node-metadata",
            post(node_metadata::admin_internal_update_node_metadata),
        )
        .route(
            "/_internal/endpoints/hysteria2-self-signed-certificate",
            post(hysteria2_tls::admin_internal_hysteria2_self_signed_certificate),
        )
        .route(
            "/_internal/report-node-state",
            post(node_capability_report::admin_internal_report_node_state),
        )
        .route("/_internal/mesh/health", get(admin_internal_mesh_health))
        .route(
            "/_internal/mesh/preflight",
            post(admin_internal_mesh_preflight),
        )
        .route(
            "/_internal/mesh/reverse-readiness",
            get(admin_internal_reverse_readiness),
        )
        .route(
            "/_internal/mesh/reverse-relay",
            post(admin_internal_reverse_relay),
        )
        .route(
            "/_internal/mesh/reverse-probe",
            post(admin_internal_reverse_probe),
        )
        .route(
            "/_internal/raft/restore-node",
            post(membership_restore::admin_internal_restore_node),
        )
        .route(
            "/_internal/raft/restore-stale-learner",
            post(membership_restore::admin_internal_restore_stale_learner),
        )
        .route(
            "/_internal/raft/prune-absent-node",
            post(membership_restore::admin_internal_prune_absent_node),
        )
        .route(
            "/_internal/users/quota-summaries",
            get(admin_internal_list_user_quota_summaries),
        )
        .route(
            "/_internal/users/{user_id}/node-quotas/status",
            get(admin_internal_get_user_node_quota_status),
        )
        .route("/_internal/alerts", get(admin_internal_get_alerts))
        .route(
            "/_internal/monitors/test",
            post(service_monitors::admin_internal_test_service_monitor),
        )
        .route(
            "/_internal/history-repository/sync",
            post(history_repository::admin_internal_receive_history_repository_segment),
        )
        .route(
            "/_internal/history-repository/sync-batch",
            post(history_repository::batch::admin_internal_receive_history_repository_batch),
        )
        .route(
            "/_internal/history-repository/sync-gaps",
            post(history_repository::gaps::admin_internal_receive_history_repository_gaps),
        )
        .route(
            "/_internal/history-repository/initial-backfill",
            get(history_repository::admin_internal_initial_history_repository_backfill),
        )
        .route(
            "/_internal/history-repository/summary",
            get(history_repository::admin_internal_history_repository_summary),
        )
        .route(
            "/_internal/history-repository/status",
            get(history_repository::admin_internal_history_repository_status),
        )
        .merge(history_repository::original_source::routes())
        .merge(history_repository::prefix_recovery::routes())
        .merge(history_repository::stream_reset::routes())
        .route(
            "/_internal/history-repository/recovery",
            post(history_repository::recovery::admin_internal_history_repository_recovery),
        )
        .route(
            "/_internal/history-repository/quota",
            post(history_repository::quota::admin_internal_history_repository_quota),
        )
        .route(
            "/_internal/raft/prepare-hysteria2-downgrade",
            post(hysteria2_downgrade::prepare),
        )
        .route(
            "/_internal/history-repository/recovery-preflight",
            get(history_repository::recovery_preflight::admin_internal_recovery_preflight),
        )
        .route(
            "/_internal/history-repository/repair",
            post(history_repository::admin_internal_history_repository_repair),
        )
        .route(
            "/_internal/history-repository/query",
            post(history_repository::admin_internal_query_history_repository),
        )
        .route(
            "/_internal/history-repository/relay-deliver",
            post(history_repository::admin_internal_deliver_history_repository_relay),
        )
        .route(
            "/_internal/history-repository/tombstone-ack",
            post(history_repository::admin_internal_acknowledge_history_repository_tombstones),
        )
        .route("/cluster/join-tokens", post(admin_create_join_token))
        .route("/config", get(admin_get_config))
        .route(
            "/console/runtime-policy",
            get(console_runtime_policy::get_runtime_policy),
        )
        .route(
            "/mihomo/resource-policy",
            get(admin_get_mihomo_resource_policy).put(admin_put_mihomo_resource_policy),
        )
        .route("/tools/mihomo/redact", post(admin_redact_mihomo_source))
        .route("/upgrade/status", get(admin_get_upgrade_status))
        .route("/upgrade/start", post(admin_start_upgrade))
        .route("/mesh/config", put(admin_update_mesh_config))
        .route("/mesh/status", get(admin_get_mesh_status))
        .route("/mesh/probes", post(admin_run_mesh_probes))
        .route("/status/events", get(admin_stream_status_events))
        .route("/nodes", get(admin_list_nodes))
        .route(
            "/nodes/versions",
            get(node_versions::admin_list_node_versions),
        )
        .route(
            "/membership-operations/{operation_id}",
            get(admin_get_membership_operation),
        )
        .route(
            "/nodes/{node_id}/delete-preview",
            get(admin_get_node_delete_preview),
        )
        .route(
            "/nodes/{node_id}/egress-probe/refresh",
            post(admin_refresh_node_egress_probe),
        )
        .route("/nodes/runtime", get(admin_list_nodes_runtime))
        .route("/nodes/{node_id}/runtime", get(admin_get_node_runtime))
        .route("/nodes/resources", get(admin_list_nodes_resources))
        .route("/nodes/{node_id}/resources", get(admin_get_node_resources))
        .route(
            "/nodes/{node_id}/resources/recent",
            get(admin_get_node_resources_recent),
        )
        .route(
            "/nodes/{node_id}/resources/history",
            get(admin_get_node_resources_history),
        )
        .route(
            "/resource-monitoring/policy",
            get(admin_get_resource_policy).put(admin_put_resource_policy),
        )
        .route(
            "/nodes/{node_id}/mihomo-resource-policy",
            get(admin_get_node_mihomo_resource_policy).put(admin_put_node_mihomo_resource_policy),
        )
        .route(
            "/nodes/{node_id}/mihomo-resource-policy/override",
            delete(admin_delete_node_mihomo_resource_policy),
        )
        .route("/nodes/{node_id}/history", get(admin_get_node_history))
        .route("/nodes/{node_id}/traffic", get(admin_get_node_traffic))
        .route("/nodes/{node_id}/ip-usage", get(admin_get_node_ip_usage))
        .route(
            "/nodes/{node_id}/tcp-connections",
            get(tcp_connections::admin_get_node_tcp_connections),
        )
        .route(
            "/nodes/{node_id}/runtime/events",
            get(admin_stream_node_runtime_events),
        )
        .route(
            "/nodes/{node_id}",
            get(admin_get_node)
                .patch(admin_patch_node)
                .delete(admin_delete_node),
        )
        .route(
            "/endpoints",
            post(admin_create_endpoint).get(admin_list_endpoints),
        )
        .route(
            "/endpoints/{endpoint_id}",
            get(admin_get_endpoint)
                .delete(admin_delete_endpoint)
                .patch(admin_patch_endpoint),
        )
        .route(
            "/endpoints/{endpoint_id}/rotate-shortid",
            post(admin_rotate_short_id),
        )
        .route(
            "/endpoints/{endpoint_id}/canary-probe",
            post(admin_probe_endpoint_canary),
        )
        .route(
            "/reality-domains",
            get(admin_list_reality_domains).post(admin_create_reality_domain),
        )
        .route(
            "/reality-domains/reorder",
            post(admin_reorder_reality_domains),
        )
        .route(
            "/reality-domains/{domain_id}",
            patch(admin_patch_reality_domain).delete(admin_delete_reality_domain),
        )
        .route("/endpoints/probe/run", post(admin_run_endpoint_probe_run))
        .route(
            "/endpoints/probe/runs/{run_id}",
            get(admin_get_endpoint_probe_run_status),
        )
        .route(
            "/endpoints/probe/runs/{run_id}/events",
            get(admin_stream_endpoint_probe_run_events),
        )
        .route(
            "/endpoints/{endpoint_id}/probe-history",
            get(admin_get_endpoint_probe_history),
        )
        .route("/users", post(admin_create_user).get(admin_list_users))
        .route(
            "/users/quota-summaries",
            get(admin_list_user_quota_summaries),
        )
        .route(
            "/quota-policy/nodes/{node_id}/weight-rows",
            get(admin_list_quota_policy_node_weight_rows),
        )
        .route(
            "/quota-policy/global-weight-rows",
            get(admin_list_quota_policy_global_weight_rows),
        )
        .route(
            "/quota-policy/global-weight-rows/{user_id}",
            put(admin_put_quota_policy_global_weight_row),
        )
        .route(
            "/quota-policy/nodes/{node_id}/policy",
            get(admin_get_quota_policy_node_policy).put(admin_put_quota_policy_node_policy),
        )
        .route(
            "/users/{user_id}",
            get(admin_get_user)
                .delete(admin_delete_user)
                .patch(admin_patch_user),
        )
        .route("/users/{user_id}/reset-token", post(admin_reset_user_token))
        .route(
            "/users/{user_id}/node-quotas/status",
            get(admin_get_user_node_quota_status),
        )
        .route("/users/{user_id}/ip-usage", get(admin_get_user_ip_usage))
        .route("/users/{user_id}/traffic", get(admin_get_user_traffic))
        .route(
            "/users/{user_id}/node-quotas",
            get(admin_list_user_node_quotas),
        )
        .route(
            "/users/{user_id}/node-quotas/{node_id}",
            put(admin_put_user_node_quota),
        )
        .route(
            "/users/{user_id}/node-weights",
            get(admin_list_user_node_weights),
        )
        .route(
            "/users/{user_id}/node-weights/{node_id}",
            put(admin_put_user_node_weight),
        )
        .route(
            "/users/{user_id}/access",
            get(admin_get_user_access).put(admin_put_user_access),
        )
        .route(
            "/users/{user_id}/subscription-mihomo-profile",
            get(admin_get_user_mihomo_profile).put(admin_put_user_mihomo_profile),
        )
        .route(
            "/users/{user_id}/subscription-mihomo-import/preview",
            post(admin_preview_user_mihomo_import),
        )
        .route(
            "/users/{user_id}/reset-credentials",
            post(admin_reset_user_credentials),
        )
        .route(
            "/_internal/endpoint-probe/run",
            post(admin_internal_endpoint_probe_run),
        )
        .route(
            "/_internal/endpoint-probe/runs/{run_id}",
            get(admin_internal_endpoint_probe_run_status),
        )
        .route(
            "/_internal/endpoint-probe/runs/{run_id}/events",
            get(admin_internal_endpoint_probe_run_events),
        )
        .route(
            "/_internal/endpoint-canary-probe",
            post(admin_internal_endpoint_canary_probe),
        )
        .route(
            "/_internal/nodes/runtime/local",
            get(admin_internal_get_local_node_runtime),
        )
        .route(
            "/_internal/nodes/resources/local",
            get(admin_internal_get_local_node_resources),
        )
        .route(
            "/_internal/nodes/resources/local/recent",
            get(admin_internal_get_local_node_resources_recent),
        )
        .route(
            "/_internal/nodes/resources/local/history",
            get(admin_internal_get_local_node_resources_history),
        )
        .route(
            "/_internal/nodes/mihomo-resource-policy/local",
            get(admin_internal_get_local_node_mihomo_resource_policy)
                .put(admin_internal_put_local_node_mihomo_resource_policy)
                .delete(admin_internal_delete_local_node_mihomo_resource_policy),
        )
        .route(
            "/_internal/nodes/egress-probe/local",
            get(admin_internal_get_local_node_egress_probe),
        )
        .route(
            "/_internal/nodes/egress-probe/local/refresh",
            post(admin_internal_refresh_local_node_egress_probe),
        )
        .route(
            "/_internal/nodes/ip-usage/local",
            get(admin_internal_get_local_node_ip_usage),
        )
        .route(
            "/_internal/nodes/tcp-connections/local",
            get(tcp_connections::admin_internal_get_local_node_tcp_connections),
        )
        .route(
            "/_internal/nodes/runtime/local/events",
            get(admin_internal_stream_local_node_runtime_events),
        )
        .route(
            "/_internal/nodes/history/local",
            get(admin_internal_get_local_node_history),
        )
        .route(
            "/_internal/nodes/{node_id}/history",
            delete(admin_internal_clear_node_history),
        )
        .route(
            "/_internal/nodes/{node_id}",
            get(admin_internal_get_node_raw),
        )
        .route(
            "/_internal/endpoints",
            get(admin_internal_list_endpoints_raw),
        )
        .route(
            "/_internal/nodes/traffic/local",
            get(admin_internal_get_local_node_traffic),
        )
        .route(
            "/_internal/users/{user_id}/ip-usage/local",
            get(admin_internal_get_local_user_ip_usage),
        )
        .route(
            "/_internal/users/{user_id}/traffic/local",
            get(admin_internal_get_local_user_traffic)
                .delete(admin_internal_clear_local_user_traffic),
        )
        .route("/alerts", get(admin_get_alerts))
        .route(
            "/history-repositories",
            get(history_repository::admin_list_history_repositories)
                .put(history_repository::admin_replace_history_repository_membership),
        )
        .route(
            "/history-repository",
            get(history_repository::admin_query_history_repository),
        )
        .merge(service_monitors::router())
        .layer(middleware::from_fn_with_state(auth_state, admin_auth))
        .layer(middleware::from_fn(
            mihomo_resource_route::no_store_mihomo_import_response,
        ));

    let api = Router::new()
        .route("/health", get(health))
        .route("/cluster/info", get(cluster_info))
        .route("/capabilities", get(api_capabilities))
        .route("/version/check", get(api_version_check))
        .route("/cluster/join", post(cluster_join))
        .route(
            "/sub/{subscription_token}/mihomo/provider",
            get(get_subscription_mihomo_provider),
        )
        .route(
            "/sub/{subscription_token}/mihomo/provider/system",
            get(get_subscription_mihomo_provider_system),
        )
        .route(
            "/mihomo/resources/{resource_id}",
            get(mihomo_resource_route::get_mihomo_resource).layer(middleware::from_fn(
                mihomo_resource_route::no_store_response,
            )),
        )
        .route("/sub/{subscription_token}", get(get_subscription))
        .merge(metrics_publication::router())
        .nest("/admin", admin)
        .fallback(fallback_not_found);

    let mut app = Router::new()
        .nest("/api", api)
        .route("/assets/{*path}", get(embedded_ui::embedded_asset))
        .fallback(embedded_ui::embedded_spa_fallback);

    if let Some(raft) = raft_rpc {
        let raft_state = crate::raft::http_rpc::RaftRpcState {
            raft,
            reconcile: app_state.reconcile.clone(),
        };
        app = match app_state.cluster_ca_key_pem.as_deref() {
            Some(cluster_ca_key_pem) => {
                app.merge(crate::raft::http_rpc::build_authenticated_raft_rpc_router(
                    raft_state,
                    crate::raft::http_rpc::RaftRpcAuth {
                        cluster_id: app_state.cluster.cluster_id.clone(),
                        local_node_id: app_state.cluster.node_id.clone(),
                        cluster_ca_key_pem: cluster_ca_key_pem.to_string(),
                        cluster_ca_cert_pem: (*app_state.cluster_ca_pem).clone(),
                        store: app_state.store.clone(),
                        bootstrap_sender: crate::raft::http_rpc::read_bootstrap_sender_marker(
                            app_state
                                .config
                                .data_dir
                                .join("cluster")
                                .join("raft_bootstrap_sender"),
                        ),
                    },
                ))
            }
            // Test fixtures without cluster identity keep the existing in-process Raft adapter.
            // A managed node always has the CA key and therefore never exposes this route.
            None => app.merge(crate::raft::http_rpc::build_raft_rpc_router(raft_state)),
        };
    }

    let app = app
        .layer(middleware::from_fn(redirect_follower_writes))
        .layer(middleware::from_fn(browser_cors))
        .layer(middleware::from_fn(embedded_ui::document_csp))
        .layer(Extension(app_state));
    (app, exported_monitor)
}

async fn admin_auth(
    State(auth): State<AdminAuthState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    if let (Some(signature), Some(ca_key_pem)) = (
        extract_internal_signature(req.headers()),
        auth.cluster_ca_key_pem.as_deref(),
    ) && signature.starts_with("v2:")
    {
        let relay_is_raft = req.uri().path().ends_with("/mesh/reverse-relay")
            && req
                .headers()
                .get(crate::reverse_mesh::RELAY_URI_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|uri| uri.starts_with("/raft/") || uri.contains("snapshot"));
        let limit = if req.uri().path().contains("history-repository/sync-batch")
            || req
                .uri()
                .path()
                .ends_with("/history-repository/original-repair")
        {
            // Batch wires are base64-encoded inside the signed JSON body. Keep a route-specific
            // envelope budget so the declared 1 MiB decoded wire limit remains usable.
            2 * 1024 * 1024
        } else if req.uri().path().contains("/raft/") || relay_is_raft {
            8 * 1024 * 1024
        } else {
            1024 * 1024
        };
        let (parts, body) = req.into_parts();
        let bytes = match axum::body::to_bytes(body, limit).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return ApiError::invalid_request("internal request body is too large")
                    .into_response();
            }
        };
        req = Request::from_parts(parts, Body::from(bytes.clone()));
        // Axum strips `/api/admin` before this middleware. The caller always signs the
        // external raw URI, so restore that mount point for canonical verification.
        let canonical_uri = format!("/api/admin{}", req.uri())
            .parse()
            .expect("canonical internal admin URI");
        let verified = match internal_auth::verify_request_v2(
            ca_key_pem,
            &auth.cluster_ca_pem,
            req.method(),
            &canonical_uri,
            req.headers(),
            &bytes,
            &auth.cluster_id,
            &auth.local_node_id,
        ) {
            Ok(verified) => verified,
            Err(_) => {
                return ApiError::unauthorized("invalid internal authentication").into_response();
            }
        };
        let route_permitted = match verified.context.route {
            internal_auth::InternalRoute::MeshV2 => req.uri().path().starts_with("/_internal/"),
            internal_auth::InternalRoute::HealthV2 => {
                req.method() == Method::GET && req.uri().path() == "/_internal/mesh/health"
            }
        };
        if !route_permitted {
            return ApiError::unauthorized("internal route is not permitted").into_response();
        }
        if verified.context.route == internal_auth::InternalRoute::HealthV2 && !bytes.is_empty() {
            return ApiError::unauthorized("mesh health requests must be bodyless").into_response();
        }
        let sender_is_member = auth
            .store
            .lock()
            .await
            .get_node(&verified.context.sender_id)
            .is_some();
        let bootstrap_health_sender = verified.context.route
            == internal_auth::InternalRoute::HealthV2
            && crate::raft::http_rpc::read_bootstrap_sender_marker(
                auth.bootstrap_sender_path.clone(),
            )
            .is_some_and(|marker| marker.sender_ids.contains(&verified.context.sender_id));
        if !sender_is_member && !bootstrap_health_sender {
            return ApiError::unauthorized("internal sender is not a cluster member")
                .into_response();
        }
        req.extensions_mut().insert(InternalSignatureAuth {
            verified: Some(verified.clone()),
        });
        let mut response = next.run(req).await;
        if let Ok(ack) = internal_auth::sign_ack_v2(
            ca_key_pem,
            &auth.cluster_ca_pem,
            &verified,
            &auth.local_node_id,
            response.status().as_u16(),
        ) && let Ok(value) = ack.parse()
        {
            response.headers_mut().insert(
                header::HeaderName::from_static(internal_auth::INTERNAL_ACK_HEADER),
                value,
            );
        }
        return response;
    }

    let Some(token) = extract_bearer_token(req.headers()) else {
        return ApiError::unauthorized("missing or invalid authorization token").into_response();
    };
    let Some(expected) = auth.admin_token_hash.as_ref() else {
        return ApiError::unauthorized("missing or invalid authorization token").into_response();
    };

    match authorize_admin_token(token, expected, &auth.cluster_id, &auth.verifier).await {
        Ok(true) => return next.run(req).await,
        Ok(false) => {}
        Err(AdminTokenVerifyError::Busy) => {
            return ApiError::too_many_requests("admin authentication is busy").into_response();
        }
        Err(AdminTokenVerifyError::Unavailable) => {
            return ApiError::internal("admin authentication is unavailable").into_response();
        }
    }

    ApiError::unauthorized("missing or invalid authorization token").into_response()
}

#[derive(Clone)]
pub(crate) struct InternalSignatureAuth {
    verified: Option<internal_auth::VerifiedRequest>,
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?;
    let raw = raw.to_str().ok()?;
    let raw = raw.strip_prefix("Bearer ")?;
    Some(raw.to_string())
}

fn extract_internal_signature(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::HeaderName::from_static(
        internal_auth::INTERNAL_SIGNATURE_HEADER,
    ))?;
    raw.to_str().ok().map(|s| s.to_string())
}

#[derive(Clone)]
struct AdminAuthState {
    admin_token_hash: Option<AdminTokenHash>,
    cluster_id: String,
    cluster_ca_key_pem: Option<String>,
    cluster_ca_pem: String,
    local_node_id: String,
    store: Arc<Mutex<JsonSnapshotStore>>,
    bootstrap_sender_path: PathBuf,
    verifier: AdminTokenVerifier,
}

pub(super) async fn authorize_admin_token(
    token: String,
    expected: &AdminTokenHash,
    cluster_id: &str,
    verifier: &AdminTokenVerifier,
) -> Result<bool, AdminTokenVerifyError> {
    if token.bytes().filter(|byte| *byte == b'.').count() == 2 {
        return Ok(crate::login_token::decode_and_validate_login_token_jwt(
            &token,
            Utc::now(),
            expected.as_str(),
            cluster_id,
        )
        .is_ok());
    }
    verifier.verify(token, expected.clone()).await
}

async fn health(Extension(state): Extension<AppState>) -> Json<serde_json::Value> {
    let snap = state.xray_health.snapshot().await;
    let cloudflared = state.cloudflared_health.snapshot().await;
    let ingress_runtime = state.node_runtime.ingress_snapshot().await;
    let xray_disabled = ingress_disables_xray(ingress_runtime.as_ref());
    let vless_https_canary = crate::vless_https_canary::load_status(
        &state.config.data_dir,
        state.config.vless_canary_bind,
    );
    Json(json!({
        "status": "ok",
        "xray": health_xray_json(&snap, xray_disabled),
        "cloudflared": {
            "status": cloudflared.status.as_str(),
            "last_ok_at": cloudflared.last_ok_at.map(|t| t.to_rfc3339()),
            "last_fail_at": cloudflared.last_fail_at.map(|t| t.to_rfc3339()),
            "down_since": cloudflared.down_since.map(|t| t.to_rfc3339()),
            "consecutive_failures": cloudflared.consecutive_failures,
            "recoveries_observed": cloudflared.recoveries_observed,
            "restart_attempts": cloudflared.restart_attempts,
            "last_restart_at": cloudflared.last_restart_at.map(|t| t.to_rfc3339()),
            "last_restart_fail_at": cloudflared.last_restart_fail_at.map(|t| t.to_rfc3339()),
            "next_restart_at": cloudflared.next_restart_at.map(|t| t.to_rfc3339()),
            "restart_backoff_secs": cloudflared.restart_backoff_secs,
            "restart_backoff_attempts": cloudflared.restart_backoff_attempts,
            "automatic_restart_enabled": cloudflared.automatic_restart_enabled,
        },
        "ingress_runtime": ingress_runtime,
        "vless_https_canary": vless_https_canary
    }))
}

fn ingress_disables_xray(ingress: Option<&IngressRuntimeSnapshot>) -> bool {
    ingress.is_some_and(|state| {
        state.runtime == crate::ingress_runtime::IngressRuntime::XpProxy.as_str()
    })
}

fn health_xray_json(snapshot: &XrayHealthSnapshot, disabled: bool) -> serde_json::Value {
    let last_ok_at = if disabled {
        None
    } else {
        snapshot.last_ok_at.map(|t| t.to_rfc3339())
    };
    let last_fail_at = if disabled {
        None
    } else {
        snapshot.last_fail_at.map(|t| t.to_rfc3339())
    };
    let down_since = if disabled {
        None
    } else {
        snapshot.down_since.map(|t| t.to_rfc3339())
    };
    let last_restart_at = if disabled {
        None
    } else {
        snapshot.last_restart_at.map(|t| t.to_rfc3339())
    };
    let last_restart_fail_at = if disabled {
        None
    } else {
        snapshot.last_restart_fail_at.map(|t| t.to_rfc3339())
    };
    let next_restart_at = if disabled {
        None
    } else {
        snapshot.next_restart_at.map(|t| t.to_rfc3339())
    };
    json!({
        "status": if disabled {
            "disabled"
        } else {
            snapshot.status.as_str()
        },
        "last_ok_at": last_ok_at,
        "last_fail_at": last_fail_at,
        "down_since": down_since,
        "consecutive_failures": if disabled { 0 } else { snapshot.consecutive_failures },
        "recoveries_observed": if disabled { 0 } else { snapshot.recoveries_observed },
        "restart_attempts": if disabled { 0 } else { snapshot.restart_attempts },
        "last_restart_at": last_restart_at,
        "last_restart_fail_at": last_restart_fail_at,
        "next_restart_at": next_restart_at,
        "restart_backoff_secs": if disabled { 0 } else { snapshot.restart_backoff_secs },
        "restart_backoff_attempts": if disabled { 0 } else { snapshot.restart_backoff_attempts },
        "automatic_restart_enabled": !disabled && snapshot.automatic_restart_enabled,
    })
}

fn raft_metrics(state: &AppState) -> openraft::RaftMetrics<RaftNodeId, RaftNodeMeta> {
    state.raft.metrics().borrow().clone()
}

fn is_leader(metrics: &openraft::RaftMetrics<RaftNodeId, RaftNodeMeta>) -> bool {
    matches!(metrics.state, openraft::ServerState::Leader)
}

fn leader_api_base_url(
    metrics: &openraft::RaftMetrics<RaftNodeId, RaftNodeMeta>,
) -> Option<String> {
    let leader_id = metrics.current_leader?;
    metrics
        .membership_config
        .nodes()
        .find(|(id, _node)| **id == leader_id)
        .map(|(_id, node)| node.api_base_url.clone())
}

async fn raft_write(
    state: &AppState,
    cmd: crate::state::DesiredStateCommand,
) -> Result<crate::state::DesiredStateApplyResult, ApiError> {
    let resp = state
        .raft
        .client_write(cmd)
        .await
        .map_err(map_raft_write_error)?;

    match resp {
        RaftClientResponse::Ok { result } => Ok(result),
        RaftClientResponse::Err {
            status,
            code,
            message,
        } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let code_static = match code.as_str() {
                "invalid_request" => "invalid_request",
                "not_found" => "not_found",
                "conflict" => "conflict",
                "revision_conflict" => "revision_conflict",
                "coordinated_upgrade_required" => "coordinated_upgrade_required",
                "unauthorized" => "unauthorized",
                _ => "internal",
            };
            Err(ApiError::new(code_static, status, message))
        }
    }
}

async fn redirect_follower_writes(req: Request<Body>, next: Next) -> Response {
    use axum::http::Method;

    let method = req.method().clone();
    let path = req.uri().path();
    let is_write = matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    let is_leader_coordinated_write = path == "/api/cluster/join";

    if !is_write || !is_leader_coordinated_write {
        return next.run(req).await;
    }

    let Some(state) = req.extensions().get::<AppState>() else {
        return ApiError::internal("missing AppState extension").into_response();
    };
    let metrics = raft_metrics(state);
    if is_leader(&metrics) {
        return next.run(req).await;
    }

    let Some(leader_base_url) = leader_api_base_url(&metrics) else {
        return ApiError::internal("no leader available").into_response();
    };

    let suffix = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(path);
    let location = format!("{}{}", leader_base_url.trim_end_matches('/'), suffix);
    Redirect::temporary(&location).into_response()
}

const CLUSTER_RUNTIME_FANOUT_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(not(test))]
const ADMIN_NODE_DELETE_RAFT_OP_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const ADMIN_NODE_DELETE_RAFT_OP_TIMEOUT: Duration = Duration::from_millis(50);

fn validate_https_origin(origin: &str) -> Result<(), ApiError> {
    let url = reqwest::Url::parse(origin)
        .map_err(|_| ApiError::invalid_request("api_base_url must be a valid URL"))?;
    if url.scheme() != "https" {
        return Err(ApiError::invalid_request("api_base_url must use https"));
    }
    if url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().contains('@')
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ApiError::invalid_request(
            "api_base_url must be an origin (no path/query)",
        ));
    }
    Ok(())
}

fn validate_cluster_join_request(
    node_id: &str,
    req: &ClusterJoinRequest,
) -> Result<RaftNodeId, ApiError> {
    if req.node_name.trim().is_empty() {
        return Err(ApiError::invalid_request("node_name is empty"));
    }
    validate_https_origin(&req.api_base_url)?;
    raft_node_id_from_ulid(node_id).map_err(|e| ApiError::invalid_request(e.to_string()))
}

async fn admin_internal_reverse_readiness(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Some(Extension(internal)) = internal else {
        return Err(ApiError::unauthorized("internal auth required"));
    };
    if !matches!(
        internal
            .verified
            .as_ref()
            .map(|request| request.context.route),
        Some(internal_auth::InternalRoute::MeshV2)
    ) {
        return Err(ApiError::unauthorized(
            "reverse readiness authentication required",
        ));
    }
    let managed_vless_endpoint = {
        let store = state.store.lock().await;
        store.list_endpoints().into_iter().any(|endpoint| {
            endpoint.node_id == state.cluster.node_id
                && crate::managed_default_endpoints::managed_default_vless_endpoint(&endpoint)
                    .is_some()
        })
    };
    let xray_ready = matches!(state.xray_health.snapshot().await.status, XrayStatus::Up);
    let reverse_ready = crate::reverse_mesh::NATIVE_REVERSE_ENABLED
        && state.reconcile.mesh_gate().load(Ordering::Acquire)
        && state.reconcile.reverse_gate().load(Ordering::Acquire)
        && xray_ready
        && managed_vless_endpoint;
    Ok(Json(json!({
        "node_id": state.cluster.node_id,
        "xray_ready": xray_ready,
        "managed_vless_endpoint": managed_vless_endpoint,
        "reverse_ready": reverse_ready,
        "health_verified": state.reverse_relay.has_any_health_verified().await,
        "reverse_assignment_capability": crate::reverse_mesh::NATIVE_REVERSE_ENABLED,
        "reverse_relay_capability": crate::reverse_mesh::NATIVE_REVERSE_ENABLED,
    })))
}

async fn admin_internal_capabilities(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<capabilities::ApiCapabilitiesResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let mut response = capabilities::capabilities_response(&state);
    let summary_v2_ready = capabilities::repository_summary_ready(&state.repository_replica);
    if summary_v2_ready {
        response
            .capabilities
            .push("admin.repository-history-summary-v3");
    }
    let managed_vless_endpoint = {
        let store = state.store.lock().await;
        store.list_endpoints().into_iter().any(|endpoint| {
            endpoint.node_id == state.cluster.node_id
                && crate::managed_default_endpoints::managed_default_vless_endpoint(&endpoint)
                    .is_some()
        })
    };
    let xray_ready = matches!(state.xray_health.snapshot().await.status, XrayStatus::Up);
    response.reverse_mesh = Some(capabilities::ReverseMeshReadiness {
        xray_ready,
        managed_vless_endpoint,
        reverse_ready: crate::reverse_mesh::NATIVE_REVERSE_ENABLED
            && state.reconcile.mesh_gate().load(Ordering::Acquire)
            && state.reconcile.reverse_gate().load(Ordering::Acquire)
            && xray_ready
            && managed_vless_endpoint,
        health_verified: state.reverse_relay.has_any_health_verified().await,
    });
    Ok(Json(response))
}

async fn admin_internal_repair_orphan_voter(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    ApiJson(req): ApiJson<InternalRepairOrphanVoterRequest>,
) -> Result<Json<InternalRepairOrphanVoterResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let preview = crate::raft_membership_guard::preview_orphan_voter_repair(
        state.raft.clone(),
        state.store.clone(),
        req.raft_node_id,
    )
    .await
    .map_err(|error| ApiError::conflict(error.to_string()))?;
    join_capability::require_membership_lifecycle_on_retained_voters(&state, preview.raft_node_id)
        .await?;

    if !req.apply {
        return Ok(Json(InternalRepairOrphanVoterResponse {
            dry_run: true,
            raft_node_id: preview.raft_node_id,
            expected_membership: preview.expected_membership,
            operation: None,
        }));
    }

    let expected_membership = req
        .expected_membership
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ApiError::invalid_request("--apply requires expected_membership"))?;
    let operation = crate::raft_membership_guard::repair_orphan_voter(
        state.raft.clone(),
        state.store.clone(),
        req.raft_node_id,
        &expected_membership,
    )
    .await
    .map_err(|error| ApiError::conflict(error.to_string()))?;
    Ok(Json(InternalRepairOrphanVoterResponse {
        dry_run: false,
        raft_node_id: req.raft_node_id,
        expected_membership: operation.expected_membership.clone(),
        operation: Some(operation),
    }))
}

async fn membership_operation_response(
    state: &AppState,
    operation_id: &str,
) -> Result<Json<MembershipOperationResponse>, ApiError> {
    let operation = state
        .store
        .lock()
        .await
        .state()
        .membership_operations
        .get(operation_id)
        .cloned()
        .ok_or_else(|| {
            ApiError::not_found(format!("membership operation not found: {operation_id}"))
        })?;
    Ok(Json(MembershipOperationResponse { operation }))
}

async fn admin_internal_get_membership_operation(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Path(operation_id): Path<String>,
) -> Result<Json<MembershipOperationResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    membership_operation_response(&state, &operation_id).await
}

async fn admin_get_membership_operation(
    Extension(state): Extension<AppState>,
    Path(operation_id): Path<String>,
) -> Result<Json<MembershipOperationResponse>, ApiError> {
    membership_operation_response(&state, &operation_id).await
}

async fn admin_create_join_token(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<CreateJoinTokenRequest>,
) -> Result<Json<CreateJoinTokenResponse>, ApiError> {
    let metrics = raft_metrics(&state);
    if !is_leader(&metrics) {
        return Err(ApiError::invalid_request("not leader"));
    }

    let ca_key_pem = state
        .cluster_ca_key_pem
        .as_ref()
        .clone()
        .ok_or_else(|| ApiError::internal("cluster ca key is not available on this node"))?;

    let token = JoinToken::issue_signed_at(
        state.cluster.cluster_id.clone(),
        state.config.api_base_url.clone(),
        state.cluster_ca_pem.as_str(),
        req.ttl_seconds,
        Utc::now(),
        &ca_key_pem,
    );
    Ok(Json(CreateJoinTokenResponse {
        join_token: token.encode_base64url_json(),
    }))
}

async fn cluster_join(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<ClusterJoinRequest>,
) -> Result<Json<ClusterJoinResponse>, ApiError> {
    let metrics = raft_metrics(&state);
    if !is_leader(&metrics) {
        return Err(ApiError::invalid_request("not leader"));
    }

    let token = JoinToken::decode_base64url_json(&req.join_token)
        .map_err(|e| ApiError::invalid_request(e.to_string()))?;

    let ca_key_pem = state
        .cluster_ca_key_pem
        .as_ref()
        .clone()
        .ok_or_else(|| ApiError::internal("cluster ca key is not available on this node"))?;

    token
        .validate_one_time_secret(&ca_key_pem)
        .map_err(|e| ApiError::invalid_request(e.to_string()))?;
    if token.cluster_id != state.cluster.cluster_id {
        return Err(ApiError::invalid_request("join token cluster_id mismatch"));
    }
    let node_id = token.token_id.clone();
    let raft_node_id = validate_cluster_join_request(&node_id, &req)?;
    let _membership_operation_guard = crate::raft_membership_guard::membership_operation_gate()
        .lock_owned()
        .await;
    state
        .raft
        .ensure_linearizable()
        .await
        .map_err(|error| ApiError::conflict(error.to_string()))?;
    if !req.xmux_settings_v1
        && state
            .store
            .lock()
            .await
            .list_endpoints()
            .iter()
            .any(|endpoint| {
                endpoint
                    .meta
                    .get("mihomo_xmux")
                    .is_some_and(|value| !value.is_null())
            })
    {
        return Err(ApiError::new(
            "coordinated_upgrade_required",
            StatusCode::CONFLICT,
            "joining XP must support XMUX settings while the cluster contains custom XMUX configuration",
        ));
    }
    let request_fingerprint = crate::join_session::JoinSession::request_fingerprint(
        &req.node_name,
        &req.access_host,
        &req.api_base_url,
        &req.csr_pem,
    )
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let reservation =
        join_protocol::resolve_reservation(&state, &req, &token, &request_fingerprint, &ca_key_pem)
            .await?;
    let existing_session = reservation.existing;
    let activation_deadline = reservation.activation_deadline;
    let signed_cert_pem = reservation.signed_cert_pem;
    let bootstrap_sender_ids = join_protocol::bootstrap_sender_ids(&state).await;
    let reverse_mesh_bootstrap = if existing_session.is_some() {
        join_protocol::reverse_bootstrap_marker(&state, &node_id).await
    } else {
        None
    };
    join_capability::require_membership_lifecycle_on_voters(&state).await?;
    crate::join_coordinator::migrate_one_legacy_join_session(&state.raft, &state.store)
        .await
        .map_err(|error| ApiError::conflict(error.to_string()))?;
    if existing_session.is_none() {
        crate::join_admission::require_fresh_join_admission(
            state.raft.clone(),
            state.store.clone(),
            &node_id,
            raft_node_id,
        )
        .await
        .map_err(|error| ApiError::conflict(error.to_string()))?;
        // A rejoin already owns the durable Restore that registers this learner and promotes it
        // after catch-up. Minting a second Join operation here would violate the one-operation
        // rule, so replay bootstrap material and let the Restore lifecycle advance the target.
        if node_rejoin::owns_active_restore(&state, &node_id, raft_node_id).await {
            return Ok(Json(ClusterJoinResponse {
                node_id,
                leader_node_id: state.cluster.node_id.clone(),
                bootstrap_sender_ids,
                reverse_mesh_bootstrap: None,
                activation_deadline,
                signed_cert_pem,
                cluster_ca_pem: (*state.cluster_ca_pem).clone(),
                cluster_ca_key_pem: ca_key_pem,
                xp_admin_token_hash: state.config.admin_token_hash.clone(),
            }));
        }
    }
    if existing_session.as_ref().is_some_and(|session| {
        matches!(
            session.status,
            crate::join_session::JoinSessionStatus::LearnerRegistered
                | crate::join_session::JoinSessionStatus::Consumed
        )
    }) {
        return Ok(Json(ClusterJoinResponse {
            node_id,
            leader_node_id: state.cluster.node_id.clone(),
            bootstrap_sender_ids,
            reverse_mesh_bootstrap,
            activation_deadline,
            signed_cert_pem,
            cluster_ca_pem: (*state.cluster_ca_pem).clone(),
            cluster_ca_key_pem: ca_key_pem,
            xp_admin_token_hash: state.config.admin_token_hash.clone(),
        }));
    }
    if existing_session.is_some() {
        let has_join_operation = state
            .store
            .lock()
            .await
            .state()
            .active_membership_operation()
            .is_some_and(|operation| {
                operation.kind == crate::state::MembershipOperationKind::Join
                    && operation.raft_node_id == raft_node_id
                    && operation.node_id.as_deref() == Some(node_id.as_str())
            });
        if !has_join_operation {
            return Err(ApiError::conflict(
                "pending join session has no durable lifecycle operation; promotion is blocked",
            ));
        }
        // The coordinator alone advances a reservation after it observes the exact learner
        // membership shape. Retrying the same request only replays bootstrap material.
        return Ok(Json(ClusterJoinResponse {
            node_id,
            leader_node_id: state.cluster.node_id.clone(),
            bootstrap_sender_ids,
            reverse_mesh_bootstrap,
            activation_deadline,
            signed_cert_pem,
            cluster_ca_pem: (*state.cluster_ca_pem).clone(),
            cluster_ca_key_pem: ca_key_pem,
            xp_admin_token_hash: state.config.admin_token_hash.clone(),
        }));
    }
    let node = Node {
        node_id: node_id.clone(),
        node_name: req.node_name.clone(),
        access_host: req.access_host.clone(),
        api_base_url: req.api_base_url.clone(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    };
    let expected_membership =
        crate::raft_membership_guard::membership_revision(&raft_metrics(&state))
            .map_err(|error| ApiError::internal(error.to_string()))?;
    let operation = crate::state::MembershipOperation {
        operation_id: uuid::Uuid::new_v4().to_string(),
        kind: crate::state::MembershipOperationKind::Join,
        raft_node_id,
        node_id: Some(node_id.clone()),
        expected_membership: expected_membership.clone(),
        phase: crate::state::MembershipOperationPhase::Prepared,
        legacy: false,
        remove_learner: false,
        delete_endpoints: false,
        expected_endpoint_ids: Vec::new(),
        expected_endpoint_tags: Vec::new(),
        created_at: Utc::now().to_rfc3339(),
        next_retry_at: None,
        terminal_at: None,
        evidence: Some("join reservation accepted".to_string()),
    };
    let reservation_log_index = raft_metrics(&state)
        .last_log_index
        .unwrap_or(0)
        .saturating_add(1);
    let _ = raft_write(
        &state,
        crate::state::DesiredStateCommand::BeginMembershipOperation {
            operation: Box::new(operation),
            node: Some(node.clone()),
            join_session: Some(crate::join_session::JoinSession {
                node_id: node_id.clone(),
                request_fingerprint: request_fingerprint.clone(),
                signed_cert_pem: signed_cert_pem.clone(),
                token_expires_at: token.expires_at.to_rfc3339(),
                activation_deadline: activation_deadline.clone(),
                required_log_index: reservation_log_index,
                status: crate::join_session::JoinSessionStatus::Reserved,
                terminal_at: None,
            }),
        },
    )
    .await?;

    state
        .raft
        .ensure_linearizable()
        .await
        .map_err(|error| ApiError::conflict(error.to_string()))?;
    if crate::raft_membership_guard::membership_revision(&raft_metrics(&state))
        .map_err(|error| ApiError::internal(error.to_string()))?
        != expected_membership
    {
        let _ = transition_membership_operation(
            &state,
            raft_node_id,
            crate::state::MembershipOperationPhase::Blocked,
            "membership revision changed before learner registration",
        )
        .await?;
        return Err(ApiError::conflict(
            "membership revision changed before learner registration",
        ));
    }

    state
        .raft
        .add_learner(
            raft_node_id,
            RaftNodeMeta {
                name: node.node_name.clone(),
                api_base_url: node.api_base_url.clone(),
                raft_endpoint: node.api_base_url.clone(),
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("join add_learner failed: {e}")))?;

    let reverse_mesh_bootstrap = join_protocol::prepare_reverse_bootstrap(&state, &node_id).await?;

    Ok(Json(ClusterJoinResponse {
        node_id,
        leader_node_id: state.cluster.node_id.clone(),
        bootstrap_sender_ids,
        reverse_mesh_bootstrap,
        activation_deadline,
        signed_cert_pem,
        cluster_ca_pem: (*state.cluster_ca_pem).clone(),
        cluster_ca_key_pem: ca_key_pem,
        xp_admin_token_hash: state.config.admin_token_hash.clone(),
    }))
}

async fn transition_membership_operation(
    state: &AppState,
    raft_node_id: RaftNodeId,
    phase: crate::state::MembershipOperationPhase,
    evidence: &str,
) -> Result<Option<crate::state::MembershipOperation>, ApiError> {
    let Some(mut operation) = state
        .store
        .lock()
        .await
        .state()
        .active_membership_operation()
        .filter(|operation| operation.raft_node_id == raft_node_id)
        .cloned()
    else {
        return Ok(None);
    };
    if phase != crate::state::MembershipOperationPhase::Blocked {
        operation.expected_membership =
            crate::raft_membership_guard::membership_revision(&raft_metrics(state))
                .map_err(|error| ApiError::internal(error.to_string()))?;
    }
    operation.phase = phase;
    operation.evidence = Some(evidence.to_string());
    if operation.phase.is_terminal() {
        operation.terminal_at = Some(Utc::now().to_rfc3339());
    }
    let _ = raft_write(
        state,
        crate::state::DesiredStateCommand::TransitionMembershipOperation {
            operation: operation.clone(),
        },
    )
    .await?;
    Ok(Some(operation))
}

#[derive(Debug, Deserialize)]
struct NodeRuntimeQuery {
    events_limit: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminNodeRuntimeListItem {
    node_id: String,
    node_name: String,
    api_base_url: String,
    access_host: String,
    summary: NodeRuntimeSummary,
    components: Vec<ComponentRuntimeStatus>,
    ingress_runtime: Option<IngressRuntimeSnapshot>,
    recent_slots: Vec<NodeRuntimeHistorySlot>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AdminNodesRuntimeResponse {
    partial: bool,
    unreachable_nodes: Vec<String>,
    items: Vec<AdminNodeRuntimeListItem>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminNodeRuntimeDetailResponse {
    node: Node,
    summary: NodeRuntimeSummary,
    components: Vec<ComponentRuntimeStatus>,
    ingress_runtime: Option<IngressRuntimeSnapshot>,
    recent_slots: Vec<NodeRuntimeHistorySlot>,
    events: Vec<NodeRuntimeEvent>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminNodeHistoryResponse {
    node: Node,
    history: Option<NodeHistorySnapshot>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminNodeTrafficResponse {
    node: Node,
    traffic: TrafficReport,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminInternalNodeTrafficLocalResponse {
    node: Node,
    traffic: TrafficReport,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminUserTrafficResponse {
    user: UserTrafficUserSummary,
    traffic: TrafficReport,
    nodes: Vec<UserTrafficNodeOption>,
    partial: bool,
    unreachable_nodes: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct UserTrafficUserSummary {
    user_id: String,
    display_name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminInternalUserTrafficLocalResponse {
    node: Node,
    traffic: TrafficReport,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminInternalNodeRuntimeLocalResponse {
    node_id: String,
    summary: NodeRuntimeSummary,
    components: Vec<ComponentRuntimeStatus>,
    ingress_runtime: Option<IngressRuntimeSnapshot>,
    recent_slots: Vec<NodeRuntimeHistorySlot>,
    events: Vec<NodeRuntimeEvent>,
}

impl From<LocalNodeRuntimeSnapshot> for AdminInternalNodeRuntimeLocalResponse {
    fn from(value: LocalNodeRuntimeSnapshot) -> Self {
        Self {
            node_id: value.node_id,
            summary: value.summary,
            components: value.components,
            ingress_runtime: value.ingress_runtime,
            recent_slots: value.recent_slots,
            events: value.events,
        }
    }
}

#[derive(Debug, Deserialize)]
struct IpUsageQuery {
    window: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TrafficQuery {
    window: Option<String>,
    node_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminNodeIpUsageResponse {
    node: Node,
    window: IpUsageWindow,
    geo_source: IpGeoSource,
    window_start: String,
    window_end: String,
    warnings: Vec<IpUsageWarning>,
    unique_ip_series: Vec<UniqueIpPoint>,
    timeline: Vec<TimelineLane>,
    ips: Vec<IpListEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminInternalNodeIpUsageLocalResponse {
    node: Node,
    window: IpUsageWindow,
    geo_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    geo_source_v2: Option<IpGeoSource>,
    window_start: String,
    window_end: String,
    warnings: Vec<IpUsageWarning>,
    unique_ip_series: Vec<UniqueIpPoint>,
    timeline: Vec<TimelineLane>,
    ips: Vec<IpListEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminInternalUserIpUsageLocalResponse {
    node: Node,
    window: IpUsageWindow,
    geo_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    geo_source_v2: Option<IpGeoSource>,
    window_start: String,
    window_end: String,
    warnings: Vec<IpUsageWarning>,
    unique_ip_series: Vec<UniqueIpPoint>,
    timeline: Vec<TimelineLane>,
    ips: Vec<IpListEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminUserIpUsageNodeGroup {
    node: Node,
    geo_source: IpGeoSource,
    window_start: String,
    window_end: String,
    warnings: Vec<IpUsageWarning>,
    unique_ip_series: Vec<UniqueIpPoint>,
    timeline: Vec<TimelineLane>,
    ips: Vec<IpListEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminUserIpUsageUserSummary {
    user_id: String,
    display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AdminUserIpUsageResponse {
    user: AdminUserIpUsageUserSummary,
    window: IpUsageWindow,
    partial: bool,
    unreachable_nodes: Vec<String>,
    warnings: Vec<IpUsageWarning>,
    groups: Vec<AdminUserIpUsageNodeGroup>,
}

#[derive(Debug, Serialize)]
struct AdminNodeRuntimeSseHello {
    node_id: String,
    connected_at: String,
}

#[derive(Debug, Serialize)]
struct AdminNodeRuntimeSseNodeError {
    node_id: String,
    error: String,
}

#[derive(Debug, Serialize)]
struct AdminNodeRuntimeSseLagged {
    node_id: String,
    missed: u64,
}

fn runtime_event_limit(query: &NodeRuntimeQuery) -> usize {
    query.events_limit.unwrap_or(200).clamp(0, 1000) as usize
}

fn runtime_slots_unknown() -> Vec<NodeRuntimeHistorySlot> {
    let now = Utc::now();
    let base = now
        .with_minute(if now.minute() < 30 { 0 } else { 30 })
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let mut slots = Vec::with_capacity(7 * 24 * 2);
    for i in (0..(7 * 24 * 2)).rev() {
        let at = base - chrono::Duration::minutes((i as i64) * 30);
        slots.push(NodeRuntimeHistorySlot {
            slot_start: at.to_rfc3339_opts(SecondsFormat::Secs, true),
            status: RuntimeSummaryStatus::Unknown,
        });
    }
    slots
}

fn runtime_components_unknown() -> Vec<ComponentRuntimeStatus> {
    let mut components = Vec::new();
    for component in [
        RuntimeComponent::Xp,
        RuntimeComponent::Xray,
        RuntimeComponent::Cloudflared,
        RuntimeComponent::Ddns,
    ] {
        components.push(ComponentRuntimeStatus {
            component,
            status: RuntimeStatus::Unknown,
            last_ok_at: None,
            last_fail_at: None,
            down_since: None,
            consecutive_failures: 0,
            recoveries_observed: 0,
            restart_attempts: 0,
            last_restart_at: None,
            last_restart_fail_at: None,
            last_sync_at: None,
            current_ipv4: None,
            current_ipv6: None,
            fast_mode_until: None,
            last_error: None,
        });
    }
    components
}

fn node_runtime_list_item_from_snapshot(
    node: &Node,
    snapshot: AdminInternalNodeRuntimeLocalResponse,
) -> AdminNodeRuntimeListItem {
    AdminNodeRuntimeListItem {
        node_id: node.node_id.clone(),
        node_name: node.node_name.clone(),
        api_base_url: node.api_base_url.clone(),
        access_host: node.access_host.clone(),
        summary: snapshot.summary,
        components: snapshot.components,
        ingress_runtime: snapshot.ingress_runtime,
        recent_slots: snapshot.recent_slots,
    }
}

fn node_runtime_list_item_unreachable(node: &Node) -> AdminNodeRuntimeListItem {
    AdminNodeRuntimeListItem {
        node_id: node.node_id.clone(),
        node_name: node.node_name.clone(),
        api_base_url: node.api_base_url.clone(),
        access_host: node.access_host.clone(),
        summary: NodeRuntimeSummary {
            status: RuntimeSummaryStatus::Unknown,
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        },
        components: runtime_components_unknown(),
        ingress_runtime: None,
        recent_slots: runtime_slots_unknown(),
    }
}

fn node_runtime_detail_from_snapshot(
    node: Node,
    snapshot: AdminInternalNodeRuntimeLocalResponse,
) -> AdminNodeRuntimeDetailResponse {
    AdminNodeRuntimeDetailResponse {
        node,
        summary: snapshot.summary,
        components: snapshot.components,
        ingress_runtime: snapshot.ingress_runtime,
        recent_slots: snapshot.recent_slots,
        events: snapshot.events,
    }
}

async fn admin_list_nodes_runtime_response(
    state: &AppState,
) -> Result<AdminNodesRuntimeResponse, ApiError> {
    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let local_node_id = state.cluster.node_id.clone();

    let client = state.mesh_client.clone();
    let mut items = Vec::new();
    let mut unreachable_nodes = Vec::new();

    for node in nodes {
        if node.node_id == local_node_id {
            let local = state.node_runtime.snapshot(0).await;
            items.push(node_runtime_list_item_from_snapshot(&node, local.into()));
            continue;
        }

        let base = node.api_base_url.trim_end_matches('/');
        if base.is_empty() {
            unreachable_nodes.push(node.node_id.clone());
            items.push(node_runtime_list_item_unreachable(&node));
            continue;
        }

        let response = match send_mesh_internal_read(
            state,
            &client,
            &node,
            "/api/admin/_internal/nodes/runtime/local?events_limit=0".to_string(),
            CLUSTER_RUNTIME_FANOUT_TIMEOUT,
        )
        .await
        {
            Ok(response) => response,
            _ => {
                unreachable_nodes.push(node.node_id.clone());
                items.push(node_runtime_list_item_unreachable(&node));
                continue;
            }
        };

        if !response.status().is_success() {
            unreachable_nodes.push(node.node_id.clone());
            items.push(node_runtime_list_item_unreachable(&node));
            continue;
        }

        match response
            .json::<AdminInternalNodeRuntimeLocalResponse>()
            .await
        {
            Ok(remote) => items.push(node_runtime_list_item_from_snapshot(&node, remote)),
            Err(_) => {
                unreachable_nodes.push(node.node_id.clone());
                items.push(node_runtime_list_item_unreachable(&node));
            }
        }
    }

    items.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    unreachable_nodes.sort();
    unreachable_nodes.dedup();

    Ok(AdminNodesRuntimeResponse {
        partial: !unreachable_nodes.is_empty(),
        unreachable_nodes,
        items,
    })
}

async fn admin_list_nodes_runtime(
    Extension(state): Extension<AppState>,
) -> Result<Json<AdminNodesRuntimeResponse>, ApiError> {
    Ok(Json(admin_list_nodes_runtime_response(&state).await?))
}

async fn admin_get_node_runtime(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<NodeRuntimeQuery>,
) -> Result<Json<AdminNodeRuntimeDetailResponse>, ApiError> {
    let event_limit = runtime_event_limit(&query);
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };

    if node.node_id == state.cluster.node_id {
        let local = state.node_runtime.snapshot(event_limit).await;
        return Ok(Json(node_runtime_detail_from_snapshot(node, local.into())));
    }

    let base = node.api_base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(ApiError::internal(format!(
            "node is unreachable: {}",
            node.node_id
        )));
    }

    let client = state.mesh_client.clone();
    let response = send_mesh_internal_read(
        &state,
        &client,
        &node,
        format!("/api/admin/_internal/nodes/runtime/local?events_limit={event_limit}"),
        mesh::PEER_READ_FIRST_BYTE_BUDGET,
    )
    .await?;

    if !response.status().is_success() {
        return Err(ApiError::internal(format!(
            "node runtime request failed: {}",
            response.status()
        )));
    }

    let snapshot = response
        .json::<AdminInternalNodeRuntimeLocalResponse>()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(node_runtime_detail_from_snapshot(node, snapshot)))
}

async fn admin_get_node_history(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminNodeHistoryResponse>, ApiError> {
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    let history = state.node_history.snapshot(&node_id).await;
    Ok(Json(AdminNodeHistoryResponse { node, history }))
}

fn parse_traffic_window(query: &TrafficQuery) -> Result<TrafficWindow, ApiError> {
    TrafficWindow::parse(query.window.as_deref()).map_err(ApiError::invalid_request)
}

async fn admin_get_node_traffic(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<TrafficQuery>,
) -> Result<Json<AdminNodeTrafficResponse>, ApiError> {
    let window = parse_traffic_window(&query)?;
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    let traffic = state
        .node_history
        .node_traffic_report(&node_id, window, Utc::now())
        .await
        .ok_or_else(|| ApiError::not_found("traffic is not available yet"))?;
    Ok(Json(AdminNodeTrafficResponse { node, traffic }))
}

async fn admin_internal_get_local_node_traffic(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Query(query): Query<TrafficQuery>,
) -> Result<Json<AdminInternalNodeTrafficLocalResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let window = parse_traffic_window(&query)?;
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&state.cluster.node_id)
            .ok_or_else(|| ApiError::not_found("local node not found"))?
    };
    let traffic = state
        .node_history
        .node_traffic_report(&state.cluster.node_id, window, Utc::now())
        .await
        .ok_or_else(|| ApiError::not_found("traffic is not available yet"))?;
    Ok(Json(AdminInternalNodeTrafficLocalResponse {
        node,
        traffic,
    }))
}

async fn admin_get_user_traffic(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    Query(query): Query<TrafficQuery>,
) -> Result<Json<AdminUserTrafficResponse>, ApiError> {
    let window = parse_traffic_window(&query)?;
    let (user, all_nodes, current_node_ids) = {
        let store = state.store.lock().await;
        let user = store
            .get_user(&user_id)
            .ok_or_else(|| ApiError::not_found(format!("user not found: {user_id}")))?;
        let current_node_ids = store
            .state()
            .node_user_endpoint_memberships
            .iter()
            .filter(|membership| membership.user_id == user_id)
            .map(|membership| membership.node_id.clone())
            .collect::<BTreeSet<_>>();
        (user, store.list_nodes(), current_node_ids)
    };
    let mut relevant_node_ids = current_node_ids.clone();
    relevant_node_ids.extend(state.node_history.user_traffic_node_ids(&user_id).await);
    let selected_nodes = all_nodes
        .iter()
        .filter(|node| {
            query
                .node_id
                .as_deref()
                .is_some_and(|id| id == node.node_id)
                || (query.node_id.is_none() && relevant_node_ids.contains(&node.node_id))
        })
        .cloned()
        .collect::<Vec<_>>();
    if query.node_id.is_some() && selected_nodes.is_empty() {
        return Err(ApiError::not_found(
            "user has no traffic on the selected node",
        ));
    }
    let mut node_options = all_nodes
        .iter()
        .filter(|node| relevant_node_ids.contains(&node.node_id))
        .map(|node| {
            (
                node.node_id.clone(),
                UserTrafficNodeOption {
                    node_id: node.node_id.clone(),
                    node_name: node.node_name.clone(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();

    let local_node_id = state.cluster.node_id.clone();
    let client = state.mesh_client.clone();
    let report_now = Utc::now();
    let history = state.node_history.clone();
    let state_for_fanout = state.clone();
    let fanout_results = stream::iter(selected_nodes.into_iter().map(|node| {
        let client = client.clone();
        let state = state_for_fanout.clone();
        let local_node_id = local_node_id.clone();
        let history = history.clone();
        let request_user_id = user_id.clone();
        async move {
            let node_id = node.node_id.clone();
            if node_id == local_node_id {
                let report = history
                    .user_traffic_report(&request_user_id, Some(&node_id), window, report_now)
                    .await;
                return (node, report, false);
            }
            let base = node.api_base_url.trim_end_matches('/');
            if base.is_empty() {
                return (node, None, true);
            }
            let response = send_mesh_internal_read(
                &state,
                &client,
                &node,
                format!(
                    "/api/admin/_internal/users/{request_user_id}/traffic/local?window={}",
                    window.as_str()
                ),
                mesh::PEER_READ_FIRST_BYTE_BUDGET,
            )
            .await;
            let Ok(response) = response else {
                return (node, None, true);
            };
            if response.status() == StatusCode::NOT_FOUND {
                return (node, None, false);
            }
            if !response.status().is_success() {
                return (node, None, true);
            }
            match response
                .json::<AdminInternalUserTrafficLocalResponse>()
                .await
            {
                Ok(remote) => (node, Some(remote.traffic), false),
                Err(_) => (node, None, true),
            }
        }
    }))
    .buffer_unordered(4)
    .collect::<Vec<_>>()
    .await;
    let mut reports = Vec::new();
    let mut unreachable_nodes = Vec::new();
    let mut missing_active_node_report = false;
    for (node, report, unreachable) in fanout_results {
        if unreachable {
            unreachable_nodes.push(node.node_id.clone());
        }
        if report.is_none()
            && !unreachable
            && query.node_id.is_none()
            && current_node_ids.contains(&node.node_id)
        {
            missing_active_node_report = true;
        }
        if let Some(report) = report {
            node_options.insert(
                node.node_id.clone(),
                UserTrafficNodeOption {
                    node_id: node.node_id,
                    node_name: node.node_name,
                },
            );
            reports.push(report);
        }
    }
    if reports.is_empty() && unreachable_nodes.is_empty() {
        return Err(ApiError::not_found("traffic is not available yet"));
    }
    let mut traffic = merge_traffic_reports(&reports, window, Utc::now());
    if missing_active_node_report {
        traffic.partial = true;
        traffic
            .warnings
            .push("traffic report is missing for an active node".to_string());
        traffic.warnings.sort();
        traffic.warnings.dedup();
    }
    unreachable_nodes.sort();
    unreachable_nodes.dedup();
    let partial = traffic.partial || missing_active_node_report || !unreachable_nodes.is_empty();
    Ok(Json(AdminUserTrafficResponse {
        user: UserTrafficUserSummary {
            user_id: user.user_id,
            display_name: user.display_name,
        },
        traffic,
        nodes: node_options.into_values().collect(),
        partial,
        unreachable_nodes,
    }))
}

async fn admin_internal_get_local_user_traffic(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Query(query): Query<TrafficQuery>,
) -> Result<Json<AdminInternalUserTrafficLocalResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let window = parse_traffic_window(&query)?;
    let (user, node) = {
        let store = state.store.lock().await;
        let user = store
            .get_user(&user_id)
            .ok_or_else(|| ApiError::not_found(format!("user not found: {user_id}")))?;
        let node = store
            .get_node(&state.cluster.node_id)
            .ok_or_else(|| ApiError::not_found("local node not found"))?;
        (user, node)
    };
    let traffic = state
        .node_history
        .user_traffic_report(&user.user_id, Some(&node.node_id), window, Utc::now())
        .await
        .ok_or_else(|| ApiError::not_found("traffic is not available yet"))?;
    Ok(Json(AdminInternalUserTrafficLocalResponse {
        node,
        traffic,
    }))
}

async fn admin_internal_clear_local_user_traffic(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<StatusCode, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    state
        .node_history
        .clear_user(&user_id)
        .await
        .map_err(|error| ApiError::internal(format!("persist history deletion: {error}")))?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_ip_usage_window(query: &IpUsageQuery) -> Result<IpUsageWindow, ApiError> {
    IpUsageWindow::parse(query.window.as_deref()).map_err(ApiError::invalid_request)
}

fn ip_geo_lookup_warning(state: &AppState) -> Option<IpUsageWarning> {
    if state.geo_db_update.ip_geo_source() == IpGeoSource::Missing {
        return None;
    }
    let msg = state.geo_db_update.resolver().last_error_message()?;
    Some(IpUsageWarning {
        code: "ip_geo_lookup_failed".to_string(),
        message: format!(
            "IP geo enrichment is enabled but the upstream provider returned errors; geo fields may be empty. Last error: {msg}"
        ),
    })
}

fn node_ip_usage_response_from_report(
    node: Node,
    window: IpUsageWindow,
    geo_source: IpGeoSource,
    report: IpUsageReport,
) -> AdminNodeIpUsageResponse {
    AdminNodeIpUsageResponse {
        node,
        window,
        geo_source,
        window_start: report.window_start,
        window_end: report.window_end,
        warnings: report.warnings,
        unique_ip_series: report.unique_ip_series,
        timeline: report.timeline,
        ips: report.ips,
    }
}

fn user_ip_usage_group_from_report(
    node: Node,
    geo_source: IpGeoSource,
    report: IpUsageReport,
) -> AdminUserIpUsageNodeGroup {
    AdminUserIpUsageNodeGroup {
        node,
        geo_source,
        window_start: report.window_start,
        window_end: report.window_end,
        warnings: report.warnings,
        unique_ip_series: report.unique_ip_series,
        timeline: report.timeline,
        ips: report.ips,
    }
}

fn normalize_ip_usage_warnings(mut warnings: Vec<IpUsageWarning>) -> Vec<IpUsageWarning> {
    // Rolling upgrade compatibility: older nodes may still emit legacy warning codes that are no
    // longer meaningful after the country.is hard cut.
    warnings.retain(|warning| warning.code != "geo_db_missing");
    warnings
}

fn merge_ip_usage_warnings(groups: &[AdminUserIpUsageNodeGroup]) -> Vec<IpUsageWarning> {
    let mut warnings = Vec::<IpUsageWarning>::new();
    let mut seen = BTreeSet::<String>::new();
    for group in groups {
        for warning in &group.warnings {
            if warning.code == "geo_db_missing" {
                continue;
            }
            if seen.insert(warning.code.clone()) {
                warnings.push(warning.clone());
            }
        }
    }
    warnings
}

fn build_ip_usage_membership_views(
    store: &JsonSnapshotStore,
    node_id: &str,
    user_id: Option<&str>,
) -> Vec<InboundIpUsageMembershipView> {
    let endpoints_by_id = store
        .list_endpoints()
        .into_iter()
        .map(|endpoint| (endpoint.endpoint_id.clone(), endpoint))
        .collect::<std::collections::BTreeMap<_, _>>();

    let mut memberships = Vec::new();
    for membership in store.state().node_user_endpoint_memberships.iter() {
        if membership.node_id != node_id {
            continue;
        }
        if let Some(user_id) = user_id
            && membership.user_id != user_id
        {
            continue;
        }
        let Some(endpoint) = endpoints_by_id.get(&membership.endpoint_id) else {
            continue;
        };
        memberships.push(InboundIpUsageMembershipView {
            membership_key: crate::state::membership_key(
                &membership.user_id,
                &membership.endpoint_id,
            ),
            endpoint_id: membership.endpoint_id.clone(),
            endpoint_tag: endpoint.tag.clone(),
        });
    }
    memberships
}

fn build_local_node_ip_usage_report(
    store: &JsonSnapshotStore,
    node_id: &str,
    window: IpUsageWindow,
) -> IpUsageReport {
    let warnings = build_warnings(store.inbound_ip_usage().online_stats_unavailable);
    let memberships = build_ip_usage_membership_views(store, node_id, None);
    build_window_view(
        store.inbound_ip_usage(),
        Utc::now(),
        window,
        &memberships,
        warnings,
    )
}

fn build_local_user_node_ip_usage_report(
    store: &JsonSnapshotStore,
    user_id: &str,
    node_id: &str,
    window: IpUsageWindow,
) -> IpUsageReport {
    let warnings = build_warnings(store.inbound_ip_usage().online_stats_unavailable);
    let memberships = build_ip_usage_membership_views(store, node_id, Some(user_id));
    build_window_view(
        store.inbound_ip_usage(),
        Utc::now(),
        window,
        &memberships,
        warnings,
    )
}

async fn admin_internal_get_local_node_ip_usage(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Query(query): Query<IpUsageQuery>,
) -> Result<Json<AdminInternalNodeIpUsageLocalResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let window = parse_ip_usage_window(&query)?;
    let node = {
        let store = state.store.lock().await;
        store.get_node(&state.cluster.node_id).ok_or_else(|| {
            ApiError::not_found(format!("node not found: {}", state.cluster.node_id))
        })?
    };
    let geo_source_v2 = state.geo_db_update.ip_geo_source();
    let geo_source = geo_source_v2.as_legacy_str().to_string();
    let geo_source_v2 = Some(geo_source_v2);
    let mut report = {
        let store = state.store.lock().await;
        build_local_node_ip_usage_report(&store, &node.node_id, window)
    };
    if let Some(warning) = ip_geo_lookup_warning(&state) {
        report.warnings.push(warning);
    }
    if geo_source_v2 == Some(IpGeoSource::Missing) {
        scrub_geo_fields(&mut report.ips);
    }
    Ok(Json(AdminInternalNodeIpUsageLocalResponse {
        node,
        window,
        geo_source,
        geo_source_v2,
        window_start: report.window_start,
        window_end: report.window_end,
        warnings: report.warnings,
        unique_ip_series: report.unique_ip_series,
        timeline: report.timeline,
        ips: report.ips,
    }))
}

async fn admin_get_node_ip_usage(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<IpUsageQuery>,
) -> Result<Json<AdminNodeIpUsageResponse>, ApiError> {
    let window = parse_ip_usage_window(&query)?;
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };

    if node.node_id == state.cluster.node_id {
        let geo_source = state.geo_db_update.ip_geo_source();
        let mut report = {
            let store = state.store.lock().await;
            build_local_node_ip_usage_report(&store, &node.node_id, window)
        };
        if let Some(warning) = ip_geo_lookup_warning(&state) {
            report.warnings.push(warning);
        }
        if geo_source == IpGeoSource::Missing {
            scrub_geo_fields(&mut report.ips);
        }
        return Ok(Json(node_ip_usage_response_from_report(
            node, window, geo_source, report,
        )));
    }

    let base = node.api_base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(ApiError::internal(format!(
            "node is unreachable: {}",
            node.node_id
        )));
    }

    let client = state.mesh_client.clone();
    let response = send_mesh_internal_read(
        &state,
        &client,
        &node,
        format!(
            "/api/admin/_internal/nodes/ip-usage/local?window={}",
            window.as_str()
        ),
        mesh::PEER_READ_FIRST_BYTE_BUDGET,
    )
    .await?;

    if !response.status().is_success() {
        return Err(ApiError::internal(format!(
            "node ip usage request failed: {}",
            response.status()
        )));
    }

    let remote = response
        .json::<AdminInternalNodeIpUsageLocalResponse>()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let AdminInternalNodeIpUsageLocalResponse {
        node,
        window,
        geo_source,
        geo_source_v2,
        window_start,
        window_end,
        warnings,
        unique_ip_series,
        timeline,
        ips,
    } = remote;
    let geo_source = geo_source_v2.unwrap_or_else(|| IpGeoSource::from_legacy_str(&geo_source));
    let mut ips = ips;
    if geo_source == IpGeoSource::Missing {
        scrub_geo_fields(&mut ips);
    }
    Ok(Json(AdminNodeIpUsageResponse {
        node,
        window,
        geo_source,
        window_start,
        window_end,
        warnings: normalize_ip_usage_warnings(warnings),
        unique_ip_series,
        timeline,
        ips,
    }))
}

async fn admin_internal_get_local_user_ip_usage(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Path(user_id): Path<String>,
    Query(query): Query<IpUsageQuery>,
) -> Result<Json<AdminInternalUserIpUsageLocalResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let window = parse_ip_usage_window(&query)?;
    let node = {
        let store = state.store.lock().await;
        if store.get_user(&user_id).is_none() {
            return Err(ApiError::not_found(format!("user not found: {user_id}")));
        }
        store.get_node(&state.cluster.node_id).ok_or_else(|| {
            ApiError::not_found(format!("node not found: {}", state.cluster.node_id))
        })?
    };
    let geo_source_v2 = state.geo_db_update.ip_geo_source();
    let geo_source = geo_source_v2.as_legacy_str().to_string();
    let geo_source_v2 = Some(geo_source_v2);
    let mut report = {
        let store = state.store.lock().await;
        build_local_user_node_ip_usage_report(&store, &user_id, &node.node_id, window)
    };
    if let Some(warning) = ip_geo_lookup_warning(&state) {
        report.warnings.push(warning);
    }
    if geo_source_v2 == Some(IpGeoSource::Missing) {
        scrub_geo_fields(&mut report.ips);
    }
    Ok(Json(AdminInternalUserIpUsageLocalResponse {
        node,
        window,
        geo_source,
        geo_source_v2,
        window_start: report.window_start,
        window_end: report.window_end,
        warnings: report.warnings,
        unique_ip_series: report.unique_ip_series,
        timeline: report.timeline,
        ips: report.ips,
    }))
}

async fn admin_get_user_ip_usage(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    Query(query): Query<IpUsageQuery>,
) -> Result<Json<AdminUserIpUsageResponse>, ApiError> {
    let window = parse_ip_usage_window(&query)?;
    let (user, relevant_nodes) = {
        let store = state.store.lock().await;
        let user = store
            .get_user(&user_id)
            .ok_or_else(|| ApiError::not_found(format!("user not found: {user_id}")))?;
        let nodes_by_id = store
            .list_nodes()
            .into_iter()
            .map(|node| (node.node_id.clone(), node))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut relevant = Vec::<Node>::new();
        let mut seen = BTreeSet::<String>::new();
        for membership in store.state().node_user_endpoint_memberships.iter() {
            if membership.user_id != user_id {
                continue;
            }
            if !seen.insert(membership.node_id.clone()) {
                continue;
            }
            if let Some(node) = nodes_by_id.get(&membership.node_id) {
                relevant.push(node.clone());
            }
        }
        (user, relevant)
    };

    let local_node_id = state.cluster.node_id.clone();
    let mut groups = Vec::<AdminUserIpUsageNodeGroup>::new();
    let mut unreachable_nodes = Vec::<String>::new();

    let client = state.mesh_client.clone();
    for node in relevant_nodes {
        if node.node_id == local_node_id {
            let geo_source = state.geo_db_update.ip_geo_source();
            let mut report = {
                let store = state.store.lock().await;
                build_local_user_node_ip_usage_report(&store, &user_id, &node.node_id, window)
            };
            if let Some(warning) = ip_geo_lookup_warning(&state) {
                report.warnings.push(warning);
            }
            if geo_source == IpGeoSource::Missing {
                scrub_geo_fields(&mut report.ips);
            }
            groups.push(user_ip_usage_group_from_report(node, geo_source, report));
            continue;
        }

        let base = node.api_base_url.trim_end_matches('/');
        if base.is_empty() {
            unreachable_nodes.push(node.node_id.clone());
            continue;
        }

        let response = match send_mesh_internal_read(
            &state,
            &client,
            &node,
            format!(
                "/api/admin/_internal/users/{user_id}/ip-usage/local?window={}",
                window.as_str()
            ),
            mesh::PEER_READ_FIRST_BYTE_BUDGET,
        )
        .await
        {
            Ok(response) => response,
            _ => {
                unreachable_nodes.push(node.node_id.clone());
                continue;
            }
        };

        if !response.status().is_success() {
            unreachable_nodes.push(node.node_id.clone());
            continue;
        }

        match response
            .json::<AdminInternalUserIpUsageLocalResponse>()
            .await
        {
            Ok(remote) => {
                let AdminInternalUserIpUsageLocalResponse {
                    node,
                    window: _,
                    geo_source,
                    geo_source_v2,
                    window_start,
                    window_end,
                    warnings,
                    unique_ip_series,
                    timeline,
                    ips,
                } = remote;
                let geo_source =
                    geo_source_v2.unwrap_or_else(|| IpGeoSource::from_legacy_str(&geo_source));
                let mut ips = ips;
                if geo_source == IpGeoSource::Missing {
                    scrub_geo_fields(&mut ips);
                }
                groups.push(AdminUserIpUsageNodeGroup {
                    node,
                    geo_source,
                    window_start,
                    window_end,
                    warnings: normalize_ip_usage_warnings(warnings),
                    unique_ip_series,
                    timeline,
                    ips,
                });
            }
            Err(_) => unreachable_nodes.push(node.node_id.clone()),
        }
    }

    groups.sort_by(|a, b| a.node.node_id.cmp(&b.node.node_id));
    unreachable_nodes.sort();
    unreachable_nodes.dedup();
    let warnings = merge_ip_usage_warnings(&groups);

    Ok(Json(AdminUserIpUsageResponse {
        user: AdminUserIpUsageUserSummary {
            user_id: user.user_id,
            display_name: user.display_name,
        },
        window,
        partial: !unreachable_nodes.is_empty(),
        unreachable_nodes,
        warnings,
        groups,
    }))
}

async fn forward_local_node_runtime_events(
    handle: NodeRuntimeHandle,
    node_id: String,
    event_limit: usize,
    tx: mpsc::Sender<Event>,
) {
    let snapshot = handle.snapshot(event_limit).await;
    if tx
        .send(sse_json_event(
            "snapshot",
            &AdminInternalNodeRuntimeLocalResponse::from(snapshot),
        ))
        .await
        .is_err()
    {
        return;
    }

    let mut rx = handle.subscribe();
    loop {
        if tx.is_closed() {
            return;
        }
        match rx.recv().await {
            Ok(event) => {
                if tx.send(sse_json_event("event", &event)).await.is_err() {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                let _ = tx
                    .send(sse_json_event(
                        "lagged",
                        &AdminNodeRuntimeSseLagged {
                            node_id: node_id.clone(),
                            missed,
                        },
                    ))
                    .await;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn forward_remote_node_runtime_events(
    state: AppState,
    client: MeshAwareHttpClient,
    node: Node,
    tx: mpsc::Sender<Event>,
) {
    let node_id = node.node_id.clone();
    let response = match send_mesh_internal_stream_read(
        &state,
        &client,
        &node,
        "/api/admin/_internal/nodes/runtime/local/events".to_string(),
        mesh::PEER_STREAM_FIRST_BYTE_BUDGET,
    )
    .await
    {
        Ok(response) => response,
        Err(err) => {
            let _ = tx
                .send(sse_json_event(
                    "node_error",
                    &AdminNodeRuntimeSseNodeError {
                        node_id,
                        error: err.message,
                    },
                ))
                .await;
            return;
        }
    };

    if !response.status().is_success() {
        let _ = tx
            .send(sse_json_event(
                "node_error",
                &AdminNodeRuntimeSseNodeError {
                    node_id,
                    error: format!("http {}", response.status()),
                },
            ))
            .await;
        return;
    }

    let mut buffer = String::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if tx.is_closed() {
            return;
        }

        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = tx
                    .send(sse_json_event(
                        "node_error",
                        &AdminNodeRuntimeSseNodeError {
                            node_id,
                            error: err.to_string(),
                        },
                    ))
                    .await;
                return;
            }
        };

        let chunk_text = String::from_utf8_lossy(bytes.as_ref()).replace("\r\n", "\n");
        buffer.push_str(&chunk_text);

        while let Some(split) = buffer.find("\n\n") {
            let frame = buffer[..split].to_string();
            buffer = buffer[split + 2..].to_string();

            let mut event_type: Option<String> = None;
            let mut data_lines: Vec<&str> = Vec::new();
            for line in frame.lines() {
                let line = line.trim_end_matches('\r');
                if line.starts_with(':') {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("event:") {
                    event_type = Some(rest.trim().to_string());
                    continue;
                }
                if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim_start());
                }
            }

            let Some(event_type) = event_type else {
                continue;
            };
            let data = data_lines.join("\n");
            if data.is_empty() {
                continue;
            }

            if tx
                .send(Event::default().event(event_type).data(data))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

async fn admin_stream_node_runtime_events(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<NodeRuntimeQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send>, ApiError> {
    let event_limit = runtime_event_limit(&query);
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };

    let hello = AdminNodeRuntimeSseHello {
        node_id: node_id.clone(),
        connected_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    };

    let mut initial_events = VecDeque::new();
    initial_events.push_back(sse_json_event("hello", &hello));

    let (tx, rx) = mpsc::channel::<Event>(512);
    if node.node_id == state.cluster.node_id {
        let handle = state.node_runtime.clone();
        tokio::spawn(async move {
            forward_local_node_runtime_events(handle, node_id, event_limit, tx).await;
        });
    } else {
        let base = node.api_base_url.trim_end_matches('/');
        if base.is_empty() {
            initial_events.push_back(sse_json_event(
                "node_error",
                &AdminNodeRuntimeSseNodeError {
                    node_id,
                    error: "node is unreachable".to_string(),
                },
            ));
        } else {
            let client = state.mesh_client.clone();
            let state_for_remote = state.clone();
            tokio::spawn(async move {
                forward_remote_node_runtime_events(state_for_remote, client, node, tx).await;
            });
        }
    }

    let out_stream = stream::unfold((initial_events, rx), |(mut initial, mut rx)| async move {
        if let Some(event) = initial.pop_front() {
            return Some((Ok(event), (initial, rx)));
        }
        let next = rx.recv().await?;
        Some((Ok(next), (initial, rx)))
    });

    Ok(Sse::new(out_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(10))
            .text("keepalive"),
    ))
}

async fn admin_internal_get_local_node_runtime(
    Extension(state): Extension<AppState>,
    Query(query): Query<NodeRuntimeQuery>,
) -> Result<Json<AdminInternalNodeRuntimeLocalResponse>, ApiError> {
    let event_limit = runtime_event_limit(&query);
    let snapshot = state.node_runtime.snapshot(event_limit).await;
    Ok(Json(snapshot.into()))
}

async fn admin_internal_get_local_node_history(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<NodeHistorySnapshot>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    state
        .node_history
        .snapshot(&state.cluster.node_id)
        .await
        .map(Json)
        .ok_or_else(|| ApiError::not_found("node history is not available yet"))
}

async fn admin_internal_clear_node_history(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<StatusCode, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    // Keep membership observation and history cleanup ordered against local user preparation.
    // A failed Raft state save can leave an uncommitted in-memory removal, so require the saved
    // snapshot to agree before discarding any prepared or active destination.
    let store = state.store.lock().await;
    let durable_absence = HistoryStorage::open(&state.config.data_dir)
        .saved_state_lacks_node(&node_id)
        .map_err(|error| ApiError::internal(format!("verify durable node removal: {error}")))?;
    if store.get_node(&node_id).is_some() || !durable_absence {
        return Err(ApiError::new(
            "node_removal_pending",
            StatusCode::SERVICE_UNAVAILABLE,
            "node removal has not reached durable local state; retry cleanup",
        )
        .with_detail("retryable", true));
    }
    state
        .node_history
        .clear_node(&node_id)
        .await
        .map_err(|error| ApiError::internal(format!("persist history deletion: {error}")))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn admin_internal_stream_local_node_runtime_events(
    Extension(state): Extension<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send>, ApiError> {
    let hello = AdminNodeRuntimeSseHello {
        node_id: state.cluster.node_id.clone(),
        connected_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    };
    let mut initial_events = VecDeque::new();
    initial_events.push_back(sse_json_event("hello", &hello));

    let (tx, rx) = mpsc::channel::<Event>(512);
    let handle = state.node_runtime.clone();
    let node_id = state.cluster.node_id.clone();
    tokio::spawn(async move {
        forward_local_node_runtime_events(handle, node_id, 200, tx).await;
    });

    let out_stream = stream::unfold((initial_events, rx), |(mut initial, mut rx)| async move {
        if let Some(event) = initial.pop_front() {
            return Some((Ok(event), (initial, rx)));
        }
        let next = rx.recv().await?;
        Some((Ok(next), (initial, rx)))
    });

    Ok(Sse::new(out_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(10))
            .text("keepalive"),
    ))
}

fn admin_node_egress_probe_response(
    record: Option<NodeEgressProbeState>,
) -> Option<AdminNodeEgressProbeResponse> {
    let record = record?;
    let now = Utc::now();
    let stale = is_node_egress_probe_stale(&record, now);
    Some(AdminNodeEgressProbeResponse {
        public_ipv4: record.public_ipv4,
        public_ipv6: record.public_ipv6,
        selected_public_ip: record.selected_public_ip,
        country_code: record.geo.country,
        geo_region: record.geo.region,
        geo_city: record.geo.city,
        geo_operator: record.geo.operator,
        subscription_region: record.subscription_region,
        checked_at: record.checked_at,
        last_success_at: record.last_success_at,
        stale,
        error_summary: record.error_summary,
    })
}

fn admin_node_response(node: Node, probe: Option<NodeEgressProbeState>) -> AdminNodeResponse {
    AdminNodeResponse {
        node,
        egress_probe: admin_node_egress_probe_response(probe),
    }
}

async fn admin_internal_get_local_node_egress_probe(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<AdminNodeEgressProbeRefreshResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let probe = state.node_egress_probe.current_state().await;
    Ok(Json(AdminNodeEgressProbeRefreshResponse {
        node_id: state.cluster.node_id.clone(),
        accepted: true,
        egress_probe: admin_node_egress_probe_response(probe),
    }))
}

async fn admin_internal_refresh_local_node_egress_probe(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<AdminNodeEgressProbeRefreshResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let probe = Some(
        state
            .node_egress_probe
            .trigger_refresh()
            .await
            .map_err(ApiError::internal)?,
    );
    Ok(Json(AdminNodeEgressProbeRefreshResponse {
        node_id: state.cluster.node_id.clone(),
        accepted: true,
        egress_probe: admin_node_egress_probe_response(probe),
    }))
}

async fn admin_refresh_node_egress_probe(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminNodeEgressProbeRefreshResponse>, ApiError> {
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };

    if node.node_id == state.cluster.node_id {
        let probe = Some(
            state
                .node_egress_probe
                .trigger_refresh()
                .await
                .map_err(ApiError::internal)?,
        );
        return Ok(Json(AdminNodeEgressProbeRefreshResponse {
            node_id,
            accepted: true,
            egress_probe: admin_node_egress_probe_response(probe),
        }));
    }

    let base = node.api_base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err(ApiError::internal(format!(
            "node is unreachable: {}",
            node.node_id
        )));
    }

    let client = state.mesh_client.clone();
    let response = send_mesh_internal_request(
        &state,
        &client,
        &node,
        Method::POST,
        "/api/admin/_internal/nodes/egress-probe/local/refresh".to_string(),
        Vec::new(),
        None,
        Duration::from_secs(20),
        false,
        crate::id::new_ulid_string(),
    )
    .await?;
    if !response.status().is_success() {
        return Err(ApiError::internal(format!(
            "node egress probe refresh request failed: {}",
            response.status()
        )));
    }
    let remote = response
        .json::<AdminNodeEgressProbeRefreshResponse>()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(remote))
}

async fn admin_list_nodes(
    Extension(state): Extension<AppState>,
) -> Result<Json<Items<AdminNodeResponse>>, ApiError> {
    let store = state.store.lock().await;
    Ok(Json(Items {
        items: store
            .list_nodes()
            .into_iter()
            .map(|node| {
                let probe = store.get_node_egress_probe(&node.node_id);
                admin_node_response(node, probe)
            })
            .collect(),
    }))
}

async fn admin_get_node(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminNodeResponse>, ApiError> {
    let store = state.store.lock().await;
    let node = store
        .get_node(&node_id)
        .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?;
    let probe = store.get_node_egress_probe(&node_id);
    Ok(Json(admin_node_response(node, probe)))
}

async fn admin_internal_get_node_raw(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<Node>, ApiError> {
    let store = state.store.lock().await;
    store
        .get_node(&node_id)
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))
}

async fn admin_get_node_delete_preview(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminNodeDeletePreviewResponse>, ApiError> {
    let store = state.store.lock().await;
    if store.get_node(&node_id).is_none() {
        return Err(ApiError::not_found(format!("node not found: {node_id}")));
    }

    Ok(Json(AdminNodeDeletePreviewResponse {
        node_id: node_id.clone(),
        endpoints: store
            .list_endpoints()
            .into_iter()
            .filter(|endpoint| endpoint.node_id == node_id)
            .map(|endpoint| AdminNodeDeletePreviewEndpoint {
                endpoint_id: endpoint.endpoint_id,
                tag: endpoint.tag,
                kind: endpoint.kind,
                port: endpoint.port,
            })
            .collect(),
    }))
}

async fn admin_patch_node(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    ApiJson(req): ApiJson<PatchNodeRequest>,
) -> Result<Json<AdminNodeResponse>, ApiError> {
    if req.node_name.is_some() || req.access_host.is_some() || req.api_base_url.is_some() {
        return Err(ApiError::invalid_request(
            "node meta (node_name/access_host/api_base_url) is managed by xp-ops and cannot be edited via API",
        ));
    }

    let mut node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };

    if let Some(quota_reset) = req.quota_reset {
        node.quota_reset = quota_reset;
    }
    if let Some(quota_limit_bytes) = req.quota_limit_bytes {
        node.quota_limit_bytes = quota_limit_bytes;
    }

    let _ = raft_write(
        &state,
        crate::state::DesiredStateCommand::UpsertNode {
            node: node.clone(),
            join_session: None,
        },
    )
    .await?;
    let probe = {
        let store = state.store.lock().await;
        store.get_node_egress_probe(&node.node_id)
    };
    Ok(Json(admin_node_response(node, probe)))
}

async fn remove_raft_node_membership(
    state: &AppState,
    raft_node_id: u64,
    expected_membership: &str,
) -> Result<(), ApiError> {
    state
        .raft
        .ensure_linearizable()
        .await
        .map_err(|error| ApiError::conflict(error.to_string()))?;
    let metrics = raft_metrics(state);
    let current_membership = crate::raft_membership_guard::membership_revision(&metrics)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    if current_membership != expected_membership {
        return Err(ApiError::conflict(
            "membership revision changed before node removal",
        ));
    }
    let membership = metrics.membership_config.membership();
    if !membership
        .voter_ids()
        .any(|voter_id| voter_id == raft_node_id)
    {
        return Err(ApiError::conflict(
            "node deletion target is no longer a current voter",
        ));
    }
    state
        .raft
        .change_membership(
            openraft::ChangeMembers::RemoveVoters(BTreeSet::from([raft_node_id])),
            false,
        )
        .await
        .map_err(|e| ApiError::internal(format!("change_membership remove_voters: {e}")))?;
    if raft_metrics(state)
        .membership_config
        .membership()
        .get_node(&raft_node_id)
        .is_some()
    {
        return Err(ApiError::internal(
            "membership removal did not make the deletion target absent",
        ));
    }
    Ok(())
}

fn admin_node_delete_accepted_response(
    operation_id: String,
    phase: crate::state::MembershipOperationPhase,
) -> Response {
    (
        StatusCode::ACCEPTED,
        Json(AdminNodeDeleteAcceptedResponse {
            status_url: format!("/api/admin/membership-operations/{operation_id}"),
            operation_id,
            phase,
        }),
    )
        .into_response()
}

fn membership_removal_cleanup(
    state: &AppState,
) -> crate::raft_membership_guard::MembershipRemovalCleanup {
    crate::raft_membership_guard::MembershipRemovalCleanup {
        local_raft_node_id: raft_node_id_from_ulid(&state.cluster.node_id)
            .expect("cluster node id must be a valid raft node id"),
        local_node_id: state.cluster.node_id.clone(),
        node_history: state.node_history.clone(),
        reconcile: state.reconcile.clone(),
    }
}

fn spawn_admin_node_delete_resume(state: AppState) {
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        // A remove-node operation has two durable Raft steps before cleanup. Advance both
        // immediately when possible; the periodic guard owns any later retry.
        for _ in 0..2 {
            if let Err(error) = crate::raft_membership_guard::resume_membership_operations_once(
                state.raft.clone(),
                state.store.clone(),
            )
            .await
            {
                tracing::warn!(%error, "admin node deletion resume failed");
                return;
            }
        }
        let cleanup = membership_removal_cleanup(&state);
        if let Err(error) = crate::raft_membership_guard::finalize_remove_node_cleanup_once(
            state.raft.clone(),
            state.store.clone(),
            &cleanup,
        )
        .await
        {
            tracing::warn!(%error, "admin node deletion cleanup failed");
        }
    });
}

async fn admin_delete_node(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    Query(query): Query<DeleteNodeQuery>,
) -> Result<Response, ApiError> {
    if node_id == state.cluster.node_id {
        return Err(ApiError::invalid_request("cannot delete local node"));
    }

    let expected_endpoint_ids = query
        .expected_endpoint_ids
        .unwrap_or_default()
        .split(',')
        .filter(|endpoint_id| !endpoint_id.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();

    // Preflight validation before touching Raft membership, to avoid partial updates.
    let expected_endpoint_tags = {
        let store = state.store.lock().await;
        if store.get_node(&node_id).is_none() {
            return Err(ApiError::not_found(format!("node not found: {node_id}")));
        }
        let node_endpoints = store
            .list_endpoints()
            .into_iter()
            .filter(|endpoint| endpoint.node_id == node_id)
            .collect::<Vec<_>>();
        let node_endpoint_ids = node_endpoints
            .iter()
            .map(|endpoint| endpoint.endpoint_id.clone())
            .collect::<Vec<_>>();
        let actual_endpoint_ids = node_endpoint_ids.iter().cloned().collect::<BTreeSet<_>>();
        let expected_endpoint_ids_set = expected_endpoint_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        if query.delete_endpoints {
            if actual_endpoint_ids != expected_endpoint_ids_set {
                return Err(ApiError::conflict(
                    crate::domain::DomainError::NodeEndpointSetChanged {
                        node_id: node_id.clone(),
                    }
                    .to_string(),
                ));
            }
        } else if let Some(endpoint_id) = node_endpoint_ids.first() {
            return Err(ApiError::conflict(
                crate::domain::DomainError::NodeInUse {
                    node_id: node_id.clone(),
                    endpoint_id: endpoint_id.clone(),
                }
                .to_string(),
            ));
        }
        if query.delete_endpoints {
            node_endpoints
                .into_iter()
                .map(|endpoint| endpoint.tag)
                .collect()
        } else {
            Vec::new()
        }
    };

    let raft_node_id =
        raft_node_id_from_ulid(&node_id).map_err(|e| ApiError::invalid_request(e.to_string()))?;

    let metrics = raft_metrics(&state);
    if metrics.current_leader == Some(raft_node_id) {
        return Err(ApiError::invalid_request("cannot delete current leader"));
    }

    join_capability::require_membership_lifecycle_on_voters(&state).await?;
    crate::raft_membership_guard::require_clean_membership_for_remove_node(
        state.raft.clone(),
        state.store.clone(),
    )
    .await
    .map_err(|error| ApiError::conflict(error.to_string()))?;

    let _membership_operation_guard = crate::raft_membership_guard::membership_operation_gate()
        .lock_owned()
        .await;

    state
        .raft
        .ensure_linearizable()
        .await
        .map_err(|error| ApiError::conflict(error.to_string()))?;
    let metrics = raft_metrics(&state);
    if metrics.current_leader == Some(raft_node_id) {
        return Err(ApiError::invalid_request("cannot delete current leader"));
    }
    if !metrics
        .membership_config
        .membership()
        .voter_ids()
        .any(|voter_id| voter_id == raft_node_id)
    {
        return Err(ApiError::conflict(
            "node deletion requires a mapped current voter; absent and learner targets are blocked",
        ));
    }

    let expected_membership = crate::raft_membership_guard::membership_revision(&metrics)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let operation = crate::state::MembershipOperation {
        operation_id: uuid::Uuid::new_v4().to_string(),
        kind: crate::state::MembershipOperationKind::RemoveNode,
        raft_node_id,
        node_id: Some(node_id.clone()),
        expected_membership: expected_membership.clone(),
        phase: crate::state::MembershipOperationPhase::Prepared,
        legacy: false,
        remove_learner: false,
        delete_endpoints: query.delete_endpoints,
        expected_endpoint_ids: expected_endpoint_ids.clone(),
        expected_endpoint_tags,
        created_at: Utc::now().to_rfc3339(),
        next_retry_at: None,
        terminal_at: None,
        evidence: Some("admin node deletion accepted".to_string()),
    };
    let operation_id = operation.operation_id.clone();
    let _ = raft_write(
        &state,
        crate::state::DesiredStateCommand::BeginMembershipOperation {
            operation: Box::new(operation),
            node: None,
            join_session: None,
        },
    )
    .await?;

    match tokio::time::timeout(
        ADMIN_NODE_DELETE_RAFT_OP_TIMEOUT,
        remove_raft_node_membership(&state, raft_node_id, &expected_membership),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            drop(_membership_operation_guard);
            spawn_admin_node_delete_resume(state.clone());
            return Ok(admin_node_delete_accepted_response(
                operation_id,
                crate::state::MembershipOperationPhase::Prepared,
            ));
        }
    }
    transition_membership_operation(
        &state,
        raft_node_id,
        crate::state::MembershipOperationPhase::MembershipRemoved,
        "target made absent from Raft membership",
    )
    .await?;

    let out = match tokio::time::timeout(
        ADMIN_NODE_DELETE_RAFT_OP_TIMEOUT,
        raft_write(
            &state,
            crate::state::DesiredStateCommand::DeleteNode {
                node_id: node_id.clone(),
                delete_endpoints: query.delete_endpoints,
                expected_endpoint_ids,
                join_session: None,
            },
        ),
    )
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error))
            if error.code == "conflict"
                && error
                    .message
                    .contains("node endpoint set changed since delete preview") =>
        {
            transition_membership_operation(
                &state,
                raft_node_id,
                crate::state::MembershipOperationPhase::Blocked,
                "node endpoint set changed after membership removal; manual recovery required",
            )
            .await?;
            drop(_membership_operation_guard);
            return Ok(admin_node_delete_accepted_response(
                operation_id,
                crate::state::MembershipOperationPhase::Blocked,
            ));
        }
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            drop(_membership_operation_guard);
            spawn_admin_node_delete_resume(state.clone());
            return Ok(admin_node_delete_accepted_response(
                operation_id,
                crate::state::MembershipOperationPhase::MembershipRemoved,
            ));
        }
    };
    let crate::state::DesiredStateApplyResult::NodeDeleted { deleted, .. } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    if !deleted {
        return Err(ApiError::not_found(format!("node not found: {node_id}")));
    }
    drop(_membership_operation_guard);
    let cleanup = membership_removal_cleanup(&state);
    match crate::raft_membership_guard::finalize_remove_node_cleanup_once(
        state.raft.clone(),
        state.store.clone(),
        &cleanup,
    )
    .await
    {
        Ok(true) => Ok(StatusCode::NO_CONTENT.into_response()),
        Ok(false) | Err(_) => Ok(admin_node_delete_accepted_response(
            operation_id,
            crate::state::MembershipOperationPhase::MembershipRemoved,
        )),
    }
}

async fn build_admin_service_config_response(
    state: &AppState,
) -> Result<AdminServiceConfigResponse, ApiError> {
    let admin_token_present = state.config.admin_token_hash().is_some();
    let admin_token_masked = if admin_token_present {
        "********".to_string()
    } else {
        String::new()
    };
    let ip_geo_origin = state.config.ip_geo_origin.trim();
    let ip_geo_origin = if ip_geo_origin.is_empty() {
        COUNTRY_IS_ORIGIN
    } else {
        ip_geo_origin
    };
    let ip_geo_origin = ip_geo_origin.trim_end_matches('/').to_string();
    let vless_https_canary_status = crate::vless_https_canary::load_status(
        &state.config.data_dir,
        state.config.vless_canary_bind,
    );
    Ok(AdminServiceConfigResponse {
        bind: state.config.bind.to_string(),
        xray_api_addr: state.config.xray_api_addr.to_string(),
        data_dir: state.config.data_dir.display().to_string(),
        node_name: state.config.node_name.clone(),
        access_host: state.config.access_host.clone(),
        api_base_url: state.config.api_base_url.clone(),
        vless_https_canary_bind: state.config.vless_canary_bind.to_string(),
        vless_https_canary_acme_directory_url: state.config.vless_canary_acme_directory_url.clone(),
        vless_https_canary_status,
        quota_poll_interval_secs: state.config.quota_poll_interval_secs,
        quota_auto_unban: state.config.quota_auto_unban,
        ip_geo_enabled: state.config.ip_geo_enabled,
        ip_geo_origin,
        mihomo_resource_allow_private_targets: false,
        admin_token_present,
        admin_token_masked,
    })
}

async fn admin_get_config(
    Extension(state): Extension<AppState>,
) -> Result<Json<AdminServiceConfigResponse>, ApiError> {
    Ok(Json(build_admin_service_config_response(&state).await?))
}

async fn admin_get_mihomo_resource_policy(
    Extension(_state): Extension<AppState>,
) -> Result<Json<AdminMihomoResourcePolicyResponse>, ApiError> {
    // Kept for one compatibility window; authorization is node-local now.
    Ok(Json(AdminMihomoResourcePolicyResponse {
        allow_private_targets: false,
    }))
}

async fn admin_put_mihomo_resource_policy(
    Extension(_state): Extension<AppState>,
    ApiJson(req): ApiJson<PutMihomoResourcePolicyRequest>,
) -> Result<Json<AdminMihomoResourcePolicyResponse>, ApiError> {
    let _ = req.allow_private_targets;
    Err(ApiError::new(
        "gone",
        StatusCode::GONE,
        "cluster-wide Mihomo private-target policy was replaced by node CIDR policy",
    ))
}

fn node_mihomo_resource_policy_response(
    node_id: String,
    snapshot: PolicySnapshot,
) -> AdminNodeMihomoResourcePolicyResponse {
    let to_strings = |cidrs: &[ipnet::IpNet]| cidrs.iter().map(ToString::to_string).collect();
    AdminNodeMihomoResourcePolicyResponse {
        node_id,
        deployment_default_cidrs: to_strings(&snapshot.deployment_default),
        override_cidrs: snapshot.override_cidrs.as_deref().map(to_strings),
        effective_cidrs: to_strings(&snapshot.effective),
        source: snapshot.source,
        status: snapshot.status,
        error: snapshot.error,
    }
}

async fn require_node_mihomo_resource_policy_capability(
    state: &AppState,
    node: &Node,
) -> Result<(), ApiError> {
    let response =
        send_mesh_internal_capability_read(state, &state.mesh_client, node, Duration::from_secs(5))
            .await
            .map_err(|error| {
                ApiError::new(
                    "node_unreachable",
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("node is unreachable: {}", error.message),
                )
            })?;
    let MeshCapabilityProbeResponse::Verified { response, deadline } = response else {
        return Err(ApiError::new(
            "node_capability_unavailable",
            StatusCode::CONFLICT,
            "target node does not expose Mihomo private CIDR policy capability; upgrade it first",
        ));
    };
    if !response.status().is_success() {
        return Err(ApiError::new(
            "node_capability_unavailable",
            StatusCode::CONFLICT,
            "target node capability probe was not accepted; upgrade it first",
        ));
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let body = bounded_json::read_bounded_internal_json::<Value>(response, remaining)
        .await
        .map_err(|_| {
            ApiError::new(
                "node_capability_unavailable",
                StatusCode::CONFLICT,
                "target node capability response is invalid; upgrade it first",
            )
        })?;
    let supported = body
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.as_str() == Some("node.mihomo-resource-private-cidrs-v1"))
        });
    if !supported {
        return Err(ApiError::new(
            "node_capability_unavailable",
            StatusCode::CONFLICT,
            "target node does not expose Mihomo private CIDR policy capability; upgrade it first",
        ));
    }
    Ok(())
}

async fn admin_internal_get_local_node_mihomo_resource_policy(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<AdminNodeMihomoResourcePolicyResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    Ok(Json(node_mihomo_resource_policy_response(
        state.cluster.node_id.clone(),
        state.mihomo_resource_policy.snapshot().await,
    )))
}

async fn admin_internal_put_local_node_mihomo_resource_policy(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    ApiJson(req): ApiJson<PutNodeMihomoResourcePolicyRequest>,
) -> Result<Json<AdminNodeMihomoResourcePolicyResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let snapshot = state
        .mihomo_resource_policy
        .set_override(req.override_cidrs)
        .await
        .map_err(|error| ApiError::unprocessable_entity(error.to_string()))?;
    tracing::info!(
        node_id = %state.cluster.node_id,
        source = ?snapshot.source,
        cidr_count = snapshot.effective.len(),
        "Mihomo resource private CIDR override updated"
    );
    Ok(Json(node_mihomo_resource_policy_response(
        state.cluster.node_id.clone(),
        snapshot,
    )))
}

async fn admin_internal_delete_local_node_mihomo_resource_policy(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<AdminNodeMihomoResourcePolicyResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    let snapshot = state
        .mihomo_resource_policy
        .clear_override()
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    tracing::info!(
        node_id = %state.cluster.node_id,
        "Mihomo resource private CIDR override removed"
    );
    Ok(Json(node_mihomo_resource_policy_response(
        state.cluster.node_id.clone(),
        snapshot,
    )))
}

async fn admin_get_node_mihomo_resource_policy(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminNodeMihomoResourcePolicyResponse>, ApiError> {
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    if node.node_id == state.cluster.node_id {
        return Ok(Json(node_mihomo_resource_policy_response(
            node_id,
            state.mihomo_resource_policy.snapshot().await,
        )));
    }
    require_node_mihomo_resource_policy_capability(&state, &node).await?;
    let response = send_mesh_internal_read(
        &state,
        &state.mesh_client.clone(),
        &node,
        "/api/admin/_internal/nodes/mihomo-resource-policy/local".to_string(),
        mesh::PEER_READ_FIRST_BYTE_BUDGET,
    )
    .await
    .map_err(|_| {
        ApiError::new(
            "node_unreachable",
            StatusCode::SERVICE_UNAVAILABLE,
            "node is unreachable",
        )
    })?;
    if !response.status().is_success() {
        return Err(ApiError::new(
            "node_unreachable",
            StatusCode::SERVICE_UNAVAILABLE,
            "node policy request failed",
        ));
    }
    response
        .json::<AdminNodeMihomoResourcePolicyResponse>()
        .await
        .map(Json)
        .map_err(|error| ApiError::internal(error.to_string()))
}

async fn admin_put_node_mihomo_resource_policy(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
    ApiJson(req): ApiJson<PutNodeMihomoResourcePolicyRequest>,
) -> Result<Json<AdminNodeMihomoResourcePolicyResponse>, ApiError> {
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    let body = serde_json::to_vec(&req).map_err(|error| ApiError::internal(error.to_string()))?;
    if node.node_id == state.cluster.node_id {
        return admin_internal_put_local_node_mihomo_resource_policy(
            Extension(state),
            Some(Extension(InternalSignatureAuth { verified: None })),
            ApiJson(req),
        )
        .await;
    }
    require_node_mihomo_resource_policy_capability(&state, &node).await?;
    let response = send_mesh_internal_request(
        &state,
        &state.mesh_client.clone(),
        &node,
        Method::PUT,
        "/api/admin/_internal/nodes/mihomo-resource-policy/local".to_string(),
        body,
        Some("application/json".to_string()),
        Duration::from_secs(5),
        false,
        crate::id::new_ulid_string(),
    )
    .await
    .map_err(|_| {
        ApiError::new(
            "node_unreachable",
            StatusCode::SERVICE_UNAVAILABLE,
            "node is unreachable",
        )
    })?;
    if !response.status().is_success() {
        return Err(ApiError::new(
            "node_unreachable",
            StatusCode::SERVICE_UNAVAILABLE,
            "node policy request failed",
        ));
    }
    response
        .json::<AdminNodeMihomoResourcePolicyResponse>()
        .await
        .map(Json)
        .map_err(|error| ApiError::internal(error.to_string()))
}

async fn admin_delete_node_mihomo_resource_policy(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminNodeMihomoResourcePolicyResponse>, ApiError> {
    let node = {
        let store = state.store.lock().await;
        store
            .get_node(&node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?
    };
    if node.node_id == state.cluster.node_id {
        return admin_internal_delete_local_node_mihomo_resource_policy(
            Extension(state),
            Some(Extension(InternalSignatureAuth { verified: None })),
        )
        .await;
    }
    require_node_mihomo_resource_policy_capability(&state, &node).await?;
    let response = send_mesh_internal_request(
        &state,
        &state.mesh_client.clone(),
        &node,
        Method::DELETE,
        "/api/admin/_internal/nodes/mihomo-resource-policy/local".to_string(),
        Vec::new(),
        None,
        Duration::from_secs(5),
        false,
        crate::id::new_ulid_string(),
    )
    .await
    .map_err(|_| {
        ApiError::new(
            "node_unreachable",
            StatusCode::SERVICE_UNAVAILABLE,
            "node is unreachable",
        )
    })?;
    if !response.status().is_success() {
        return Err(ApiError::new(
            "node_unreachable",
            StatusCode::SERVICE_UNAVAILABLE,
            "node policy request failed",
        ));
    }
    response
        .json::<AdminNodeMihomoResourcePolicyResponse>()
        .await
        .map(Json)
        .map_err(|error| ApiError::internal(error.to_string()))
}

fn map_mihomo_redact_error(err: mihomo_redact::RedactError) -> ApiError {
    match err.kind {
        mihomo_redact::RedactErrorKind::InvalidInput => ApiError::invalid_request(err.message),
        mihomo_redact::RedactErrorKind::TooLarge => ApiError::too_large(err.message),
        mihomo_redact::RedactErrorKind::Network => {
            ApiError::new("upstream_error", StatusCode::BAD_GATEWAY, err.message)
        }
    }
}

async fn admin_redact_mihomo_source(
    ApiJson(req): ApiJson<AdminMihomoRedactRequest>,
) -> Result<Json<AdminMihomoRedactResponse>, ApiError> {
    if req.source.trim().is_empty() {
        return Err(ApiError::invalid_request("source is empty"));
    }

    let raw = match req.source_kind {
        AdminMihomoRedactSourceKind::Text => req.source,
        AdminMihomoRedactSourceKind::Url => mihomo_redact::load_text_from_url(
            &req.source,
            15,
            mihomo_redact::UrlLoadPolicy::PublicOnly,
        )
        .await
        .map_err(map_mihomo_redact_error)?,
    };

    let redacted_text = mihomo_redact::redact_loaded_text(&raw, req.source_format, req.level)
        .map_err(map_mihomo_redact_error)?;

    Ok(Json(AdminMihomoRedactResponse { redacted_text }))
}

fn build_admin_upgrade_status_response(
    state: &AppState,
) -> Result<AdminUpgradeStatusResponse, ApiError> {
    let status = read_reconciled_status(&state.config.data_dir).map_err(|e| {
        ApiError::new(
            "upgrade_status_unavailable",
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("read upgrade status: {e}"),
        )
    })?;
    Ok(AdminUpgradeStatusResponse {
        support: support_status(),
        status,
    })
}

async fn build_admin_status_snapshot(state: &AppState) -> Result<AdminStatusSnapshot, ApiError> {
    let mesh_revision = state.mesh_telemetry.snapshot().await.revision;
    Ok(AdminStatusSnapshot {
        emitted_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        health: AdminStatusHealthSnapshot { status: "ok" },
        cluster_info: build_cluster_info_response(state),
        nodes_runtime: admin_list_nodes_runtime_response(state).await?,
        alerts: admin_get_alerts_response(state, None).await?,
        upgrade: build_admin_upgrade_status_response(state)?,
        mesh_revision,
    })
}

fn admin_status_snapshot_fingerprint(snapshot: &AdminStatusSnapshot) -> serde_json::Result<String> {
    let mut value = serde_json::to_value(snapshot)?;
    normalize_admin_status_snapshot_fingerprint_value(&mut value);
    serde_json::to_string(&value)
}

fn normalize_admin_status_snapshot_fingerprint_value(value: &mut serde_json::Value) {
    let Some(snapshot) = value.as_object_mut() else {
        return;
    };
    snapshot.remove("emitted_at");
    if let Some(status) = snapshot
        .get_mut("upgrade")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|upgrade| upgrade.get_mut("status"))
        .and_then(serde_json::Value::as_object_mut)
    {
        let is_idle = status.get("state").and_then(serde_json::Value::as_str) == Some("idle");
        let has_no_job = [
            "target_tag",
            "repo",
            "started_at",
            "finished_at",
            "exit_code",
            "message",
        ]
        .into_iter()
        .all(|key| status.get(key).is_none_or(serde_json::Value::is_null));
        if is_idle && has_no_job {
            status.remove("updated_at");
        }
    }
    let Some(items) = snapshot
        .get_mut("nodes_runtime")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|runtime| runtime.get_mut("items"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for item in items {
        let Some(summary) = item
            .as_object_mut()
            .and_then(|item| item.get_mut("summary"))
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if summary.get("status").and_then(serde_json::Value::as_str) == Some("unknown") {
            summary.remove("updated_at");
        }
    }
}

async fn admin_get_upgrade_status(
    Extension(state): Extension<AppState>,
) -> Result<Json<AdminUpgradeStatusResponse>, ApiError> {
    Ok(Json(build_admin_upgrade_status_response(&state)?))
}

async fn admin_stream_status_events(
    Extension(state): Extension<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send>, ApiError> {
    let hello = AdminStatusEventsHello {
        node_id: state.cluster.node_id.clone(),
        connected_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    };

    let mut initial_events = VecDeque::new();
    initial_events.push_back(sse_json_event("hello", &hello));

    let hub = state.status_events.clone();
    let worker_hub = hub.clone();
    let state_for_worker = state.clone();
    let subscription = hub.subscribe(move |worker_guard| {
        let worker_hub = worker_hub.clone();
        let state_for_worker = state_for_worker.clone();
        tokio::spawn(worker_hub.run(state_for_worker, worker_guard));
    });
    let mut subscription = subscription;
    if let Some(event) = subscription.replay.take() {
        initial_events.push_back(event.into_sse_event());
    }

    Ok(
        Sse::new(status_events::stream_events(initial_events, subscription)).keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keepalive"),
        ),
    )
}

async fn admin_start_upgrade(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<AdminUpgradeStartRequest>,
) -> Result<Json<AdminUpgradeStatusResponse>, ApiError> {
    let member_count = state.store.lock().await.list_nodes().len();
    let v2_epoch =
        crate::internal_auth_epoch::is_v2_epoch(&state.config.data_dir).map_err(|error| {
            ApiError::new(
                "internal_auth_epoch_unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
                format!("read internal-auth epoch: {error}"),
            )
        })?;
    if member_count > 1 && !v2_epoch {
        return Err(ApiError::new(
            "coordinated_upgrade_required",
            StatusCode::CONFLICT,
            concat!(
                "a multi-node cluster must use the maintenance-window xp-ops upgrade ",
                "--allow-internal-auth-v2-cutover path before Web upgrades are enabled",
            ),
        ));
    }
    let repo = state.ops_github_repo.trim().trim_matches('/');
    let status = start_upgrade(
        &state.config.data_dir,
        req.target_tag.trim(),
        (!repo.is_empty()).then(|| repo.to_string()),
    )
    .map_err(|err| match err {
        UpgradeStartError::Active => ApiError::new(
            "upgrade_already_running",
            StatusCode::CONFLICT,
            "an upgrade job is already running",
        ),
        UpgradeStartError::Unsupported(message) => ApiError::new(
            "upgrade_unsupported",
            StatusCode::SERVICE_UNAVAILABLE,
            message,
        ),
        UpgradeStartError::InsufficientSpace(message) => ApiError::new(
            "insufficient_upgrade_space",
            StatusCode::SERVICE_UNAVAILABLE,
            message,
        ),
        UpgradeStartError::InvalidTarget(message) => {
            ApiError::new("invalid_upgrade_target", StatusCode::BAD_REQUEST, message)
        }
        UpgradeStartError::Io(err) => ApiError::new(
            "upgrade_status_unavailable",
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("write upgrade status: {err}"),
        ),
        UpgradeStartError::TriggerFailed(message) => {
            ApiError::new("upgrade_trigger_failed", StatusCode::BAD_GATEWAY, message)
        }
    })?;

    Ok(Json(AdminUpgradeStatusResponse {
        support: support_status(),
        status,
    }))
}

fn public_endpoint(mut endpoint: Endpoint) -> Endpoint {
    if endpoint.kind == EndpointKind::Hysteria2
        && let Some(meta) = endpoint.meta.as_object_mut()
    {
        meta.remove("key_pem");
    }
    endpoint
}

async fn admin_list_endpoints(
    Extension(state): Extension<AppState>,
) -> Result<Json<Items<AdminEndpointWithProbe>>, ApiError> {
    let store = state.store.lock().await;
    let now = Utc::now();
    let participant_counts = endpoint_probe_participant_counts_for_window(&store, now, 24);
    Ok(Json(Items {
        items: store
            .list_endpoints()
            .into_iter()
            .map(|endpoint| AdminEndpointWithProbe {
                probe: build_endpoint_probe_summary_with_participant_counts(
                    &store,
                    &endpoint.endpoint_id,
                    now,
                    24,
                    &participant_counts,
                ),
                endpoint: public_endpoint(endpoint),
            })
            .collect(),
    }))
}

async fn admin_internal_list_endpoints_raw(
    Extension(state): Extension<AppState>,
) -> Json<Items<Endpoint>> {
    let store = state.store.lock().await;
    Json(Items {
        items: store.list_endpoints(),
    })
}

async fn admin_get_endpoint(
    Extension(state): Extension<AppState>,
    Path(endpoint_id): Path<String>,
) -> Result<Json<AdminEndpointWithProbe>, ApiError> {
    let store = state.store.lock().await;
    let endpoint = store
        .get_endpoint(&endpoint_id)
        .ok_or_else(|| ApiError::not_found(format!("endpoint not found: {endpoint_id}")))?;
    let now = Utc::now();
    Ok(Json(AdminEndpointWithProbe {
        probe: build_endpoint_probe_summary(&store, &endpoint.endpoint_id, now, 24),
        endpoint: public_endpoint(endpoint),
    }))
}

fn probe_status_for_counts(
    participating_nodes: usize,
    sample_count: usize,
    ok_count: usize,
    skipped_count: usize,
) -> EndpointProbeStatus {
    if participating_nodes == 0 {
        return EndpointProbeStatus::Missing;
    }
    if sample_count == 0 {
        return EndpointProbeStatus::Missing;
    }
    // If not all nodes have reported, treat this hour bucket as incomplete.
    if sample_count < participating_nodes {
        return EndpointProbeStatus::Missing;
    }
    let tested_count = sample_count.saturating_sub(skipped_count);
    if tested_count == 0 {
        // Reported, but no real tests (e.g. single-node cluster with self-test skipped).
        return EndpointProbeStatus::Missing;
    }
    if ok_count == 0 {
        return EndpointProbeStatus::Down;
    }
    if ok_count >= tested_count {
        return EndpointProbeStatus::Up;
    }
    EndpointProbeStatus::Degraded
}

#[cfg(test)]
mod endpoint_probe_status_tests {
    use super::{EndpointProbeStatus, probe_status_for_counts};

    #[test]
    fn probe_status_handles_incomplete_hours_as_missing() {
        assert_eq!(
            probe_status_for_counts(3, 2, 0, 0),
            EndpointProbeStatus::Missing
        );
        assert_eq!(
            probe_status_for_counts(3, 2, 1, 0),
            EndpointProbeStatus::Missing
        );
    }

    #[test]
    fn probe_status_down_when_all_nodes_report_and_all_fail() {
        assert_eq!(
            probe_status_for_counts(3, 3, 0, 0),
            EndpointProbeStatus::Down
        );
    }

    #[test]
    fn probe_status_up_when_all_nodes_report_and_all_ok() {
        assert_eq!(probe_status_for_counts(3, 3, 3, 0), EndpointProbeStatus::Up);
    }
    #[test]
    fn probe_status_up_when_offline_nodes_do_not_participate() {
        assert_eq!(probe_status_for_counts(2, 2, 2, 0), EndpointProbeStatus::Up);
    }

    #[test]
    fn probe_status_degraded_when_offline_nodes_do_not_participate() {
        assert_eq!(
            probe_status_for_counts(2, 2, 1, 0),
            EndpointProbeStatus::Degraded
        );
    }

    #[test]
    fn probe_status_down_when_offline_nodes_do_not_participate() {
        assert_eq!(
            probe_status_for_counts(2, 2, 0, 0),
            EndpointProbeStatus::Down
        );
    }

    #[test]
    fn probe_status_degraded_when_mixed_ok_and_fail() {
        assert_eq!(
            probe_status_for_counts(3, 3, 2, 0),
            EndpointProbeStatus::Degraded
        );
        assert_eq!(
            probe_status_for_counts(3, 3, 1, 0),
            EndpointProbeStatus::Degraded
        );
    }

    #[test]
    fn probe_status_up_allows_skipped_samples_when_all_tested_ok() {
        assert_eq!(probe_status_for_counts(3, 3, 2, 1), EndpointProbeStatus::Up);
    }

    #[test]
    fn probe_status_missing_when_all_samples_are_skipped() {
        assert_eq!(
            probe_status_for_counts(1, 1, 0, 1),
            EndpointProbeStatus::Missing
        );
    }

    #[test]
    fn probe_status_degraded_when_tested_samples_mixed_even_with_skips() {
        assert_eq!(
            probe_status_for_counts(3, 3, 1, 1),
            EndpointProbeStatus::Degraded
        );
    }

    #[test]
    fn probe_status_down_when_all_tested_samples_fail_even_with_skips() {
        assert_eq!(
            probe_status_for_counts(3, 3, 0, 1),
            EndpointProbeStatus::Down
        );
    }
}

fn percentile_ms(sorted: &[u32], percentile: f64) -> Option<u32> {
    if sorted.is_empty() {
        return None;
    }
    let p = percentile.clamp(0.0, 1.0);
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted.get(idx).copied()
}

fn compute_latency_p50_p95_ms(samples: impl Iterator<Item = u32>) -> (Option<u32>, Option<u32>) {
    let mut values: Vec<u32> = samples.collect();
    values.sort_unstable();
    (percentile_ms(&values, 0.50), percentile_ms(&values, 0.95))
}

fn endpoint_probe_participant_count_for_hour(store: &JsonSnapshotStore, hour: &str) -> usize {
    store.endpoint_probe_participants_for_hour(hour).len()
}

fn endpoint_probe_participant_counts_for_window(
    store: &JsonSnapshotStore,
    now: chrono::DateTime<Utc>,
    hours: usize,
) -> BTreeMap<String, usize> {
    let now_hour = now
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let start = now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64);
    let mut counts = BTreeMap::new();

    for i in 0..hours {
        let hour_dt = start + chrono::Duration::hours(i as i64);
        let hour_key = crate::endpoint_probe::format_hour_key(hour_dt);
        counts.insert(
            hour_key.clone(),
            endpoint_probe_participant_count_for_hour(store, &hour_key),
        );
    }

    counts
}

fn build_endpoint_probe_summary(
    store: &JsonSnapshotStore,
    endpoint_id: &str,
    now: chrono::DateTime<Utc>,
    hours: usize,
) -> AdminEndpointProbeSummary {
    let participant_counts = endpoint_probe_participant_counts_for_window(store, now, hours);
    build_endpoint_probe_summary_with_participant_counts(
        store,
        endpoint_id,
        now,
        hours,
        &participant_counts,
    )
}

fn build_endpoint_probe_summary_with_participant_counts(
    store: &JsonSnapshotStore,
    endpoint_id: &str,
    now: chrono::DateTime<Utc>,
    hours: usize,
    participant_counts: &BTreeMap<String, usize>,
) -> AdminEndpointProbeSummary {
    let history = store.state().endpoint_probe_history.get(endpoint_id);

    let now_hour = now
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let start = now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64);

    let mut slots = Vec::with_capacity(hours);
    let mut latest_checked_at: Option<String> = None;
    let mut latest_latency_ms_p50: Option<u32> = None;

    for i in 0..hours {
        let hour_dt = start + chrono::Duration::hours(i as i64);
        let hour_key = crate::endpoint_probe::format_hour_key(hour_dt);
        let participating_nodes = participant_counts
            .get(&hour_key)
            .copied()
            .unwrap_or_else(|| endpoint_probe_participant_count_for_hour(store, &hour_key));

        let bucket = history.and_then(|h| h.hours.get(&hour_key));

        let sample_count = bucket.map(|b| b.by_node.len()).unwrap_or(0);
        let skipped_count = bucket
            .map(|b| b.by_node.values().filter(|s| s.skipped).count())
            .unwrap_or(0);
        let ok_count = bucket
            .map(|b| b.by_node.values().filter(|s| s.ok && !s.skipped).count())
            .unwrap_or(0);
        let (p50, _p95) = match bucket {
            Some(bucket) => compute_latency_p50_p95_ms(
                bucket
                    .by_node
                    .values()
                    .filter(|s| s.ok && !s.skipped)
                    .filter_map(|s| s.latency_ms),
            ),
            None => (None, None),
        };
        let checked_at_max = bucket
            .and_then(|b| b.by_node.values().map(|s| s.checked_at.as_str()).max())
            .map(|s| s.to_string());

        let status =
            probe_status_for_counts(participating_nodes, sample_count, ok_count, skipped_count);

        let tested_count = sample_count.saturating_sub(skipped_count);
        if tested_count > 0 {
            latest_checked_at = checked_at_max.clone();
            latest_latency_ms_p50 = p50;
        }

        slots.push(AdminEndpointProbeSlot {
            hour: hour_key,
            status,
            checked_at: checked_at_max,
            latency_ms_p50: p50,
        });
    }

    AdminEndpointProbeSummary {
        latest_checked_at,
        latest_latency_ms_p50,
        slots,
    }
}

fn build_endpoint_probe_history_response(
    store: &JsonSnapshotStore,
    endpoint_id: &str,
    now: chrono::DateTime<Utc>,
    hours: usize,
) -> AdminEndpointProbeHistoryResponse {
    let history = store.state().endpoint_probe_history.get(endpoint_id);

    let now_hour = now
        .with_minute(0)
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let start = now_hour - chrono::Duration::hours(hours.saturating_sub(1) as i64);

    let mut slots = Vec::with_capacity(hours);

    for i in 0..hours {
        let hour_dt = start + chrono::Duration::hours(i as i64);
        let hour_key = crate::endpoint_probe::format_hour_key(hour_dt);
        let participating_nodes = endpoint_probe_participant_count_for_hour(store, &hour_key);

        let bucket = history.and_then(|h| h.hours.get(&hour_key));

        let mut by_node = Vec::new();
        if let Some(bucket) = bucket {
            for (node_id, sample) in &bucket.by_node {
                by_node.push(AdminEndpointProbeHistoryNode {
                    node_id: node_id.clone(),
                    ok: sample.ok,
                    skipped: sample.skipped,
                    checked_at: sample.checked_at.clone(),
                    latency_ms: sample.latency_ms,
                    target_id: sample.target_id.clone(),
                    target_url: sample.target_url.clone(),
                    error: sample.error.clone(),
                    config_hash: sample.config_hash.clone(),
                });
            }
            by_node.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        }

        let sample_count = by_node.len();
        let skipped_count = by_node.iter().filter(|s| s.skipped).count();
        let tested_count = sample_count.saturating_sub(skipped_count);
        let ok_count = by_node.iter().filter(|s| s.ok && !s.skipped).count();
        let (p50, p95) = compute_latency_p50_p95_ms(
            by_node
                .iter()
                .filter(|s| s.ok && !s.skipped)
                .filter_map(|s| s.latency_ms),
        );

        let status =
            probe_status_for_counts(participating_nodes, sample_count, ok_count, skipped_count);

        slots.push(AdminEndpointProbeHistorySlot {
            hour: hour_key,
            status,
            participating_nodes,
            ok_count,
            sample_count,
            skipped_count,
            tested_count,
            latency_ms_p50: p50,
            latency_ms_p95: p95,
            by_node,
        });
    }

    let participating_nodes = slots
        .last()
        .map(|slot| slot.participating_nodes)
        .unwrap_or(0);

    AdminEndpointProbeHistoryResponse {
        endpoint_id: endpoint_id.to_string(),
        participating_nodes,
        expected_nodes: participating_nodes,
        slots,
    }
}

async fn admin_get_endpoint_probe_history(
    Extension(state): Extension<AppState>,
    Path(endpoint_id): Path<String>,
    Query(q): Query<EndpointProbeHistoryQuery>,
) -> Result<Json<AdminEndpointProbeHistoryResponse>, ApiError> {
    let hours = q.hours.unwrap_or(24).clamp(1, 24) as usize;
    let store = state.store.lock().await;
    if store.get_endpoint(&endpoint_id).is_none() {
        return Err(ApiError::not_found(format!(
            "endpoint not found: {endpoint_id}"
        )));
    }
    let now = Utc::now();
    Ok(Json(build_endpoint_probe_history_response(
        &store,
        &endpoint_id,
        now,
        hours,
    )))
}

async fn admin_run_endpoint_probe_run(
    Extension(state): Extension<AppState>,
) -> Result<Json<AdminEndpointProbeRunResponse>, ApiError> {
    let run_id = crate::id::new_ulid_string();
    let now = Utc::now();
    let hour = crate::endpoint_probe::format_hour_key(now);
    let config_hash = crate::endpoint_probe::probe_config_hash();

    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };

    let local_node_id = state.cluster.node_id.clone();

    let client = state.mesh_client.clone();

    let mut tasks = Vec::new();
    for node in nodes {
        let node_id = node.node_id.clone();
        let req_body = AdminInternalEndpointProbeRunRequest {
            run_id: run_id.clone(),
            hour: hour.clone(),
            config_hash: config_hash.clone(),
        };

        if node_id == local_node_id {
            let handle = state.endpoint_probe.clone();
            tasks.push(tokio::spawn(async move {
                let out = handle
                    .start_background(crate::endpoint_probe::EndpointProbeRunRequest {
                        hour: req_body.hour.clone(),
                        run_id: req_body.run_id.clone(),
                        config_hash: req_body.config_hash.clone(),
                        reason: "manual",
                    })
                    .await;
                match out {
                    Ok(accepted) => AdminEndpointProbeRunNode {
                        node_id,
                        accepted: accepted.accepted,
                        already_running: accepted.already_running,
                        error: None,
                    },
                    Err(err) => AdminEndpointProbeRunNode {
                        node_id,
                        accepted: false,
                        already_running: false,
                        error: Some(err.to_string()),
                    },
                }
            }));
            continue;
        }

        let state = state.clone();
        let client = client.clone();
        let body = serde_json::to_vec(&req_body).expect("serialize endpoint probe request");
        let request_id = req_body.run_id.clone();

        tasks.push(tokio::spawn(async move {
            let resp = match send_mesh_internal_request(
                &state,
                &client,
                &node,
                Method::POST,
                "/api/admin/_internal/endpoint-probe/run".to_string(),
                body,
                Some("application/json".to_string()),
                Duration::from_secs(3),
                false,
                request_id,
            )
            .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    return AdminEndpointProbeRunNode {
                        node_id,
                        accepted: false,
                        already_running: false,
                        error: Some(err.message),
                    };
                }
            };

            if resp.status() == StatusCode::CONFLICT {
                let body = match resp.text().await {
                    Ok(body) => body,
                    Err(err) => err.to_string(),
                };
                return AdminEndpointProbeRunNode {
                    node_id,
                    accepted: false,
                    already_running: false,
                    error: Some(if body.trim().is_empty() {
                        "conflict".to_string()
                    } else {
                        format!("conflict: {body}")
                    }),
                };
            }

            if !resp.status().is_success() {
                return AdminEndpointProbeRunNode {
                    node_id,
                    accepted: false,
                    already_running: false,
                    error: Some(format!("http {}", resp.status())),
                };
            }

            match resp.json::<AdminInternalEndpointProbeRunResponse>().await {
                Ok(out) => AdminEndpointProbeRunNode {
                    node_id,
                    accepted: out.accepted,
                    already_running: out.already_running,
                    error: None,
                },
                Err(err) => AdminEndpointProbeRunNode {
                    node_id,
                    accepted: false,
                    already_running: false,
                    error: Some(err.to_string()),
                },
            }
        }));
    }

    let mut nodes = Vec::new();
    for item in join_all(tasks).await.into_iter().flatten() {
        nodes.push(item);
    }
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

    Ok(Json(AdminEndpointProbeRunResponse {
        run_id,
        hour,
        config_hash,
        nodes,
    }))
}

fn map_probe_run_snapshot(
    snapshot: crate::endpoint_probe::EndpointProbeRunSnapshot,
) -> AdminEndpointProbeRunProgress {
    let status = match snapshot.status {
        crate::endpoint_probe::EndpointProbeRunStatus::Running => {
            AdminEndpointProbeRunProgressStatus::Running
        }
        crate::endpoint_probe::EndpointProbeRunStatus::Finished => {
            AdminEndpointProbeRunProgressStatus::Finished
        }
        crate::endpoint_probe::EndpointProbeRunStatus::Failed => {
            AdminEndpointProbeRunProgressStatus::Failed
        }
    };

    AdminEndpointProbeRunProgress {
        run_id: snapshot.run_id,
        hour: snapshot.hour,
        config_hash: snapshot.config_hash,
        status,
        endpoints_total: snapshot.endpoints_total,
        endpoints_done: snapshot.endpoints_done,
        started_at: snapshot.started_at,
        updated_at: snapshot.updated_at,
        finished_at: snapshot.finished_at,
        error: snapshot.error,
    }
}

fn map_node_status(
    run_id: &str,
    node_id: String,
    requested: Option<AdminEndpointProbeRunProgress>,
    current: Option<AdminEndpointProbeRunProgress>,
    error: Option<String>,
) -> AdminEndpointProbeRunStatusNode {
    if let Some(error) = error {
        return AdminEndpointProbeRunStatusNode {
            node_id,
            status: AdminEndpointProbeRunNodeStatus::Unknown,
            progress: requested,
            current,
            error: Some(error),
        };
    }

    if let Some(progress) = requested {
        let status = match progress.status {
            AdminEndpointProbeRunProgressStatus::Running => {
                AdminEndpointProbeRunNodeStatus::Running
            }
            AdminEndpointProbeRunProgressStatus::Finished => {
                AdminEndpointProbeRunNodeStatus::Finished
            }
            AdminEndpointProbeRunProgressStatus::Failed => AdminEndpointProbeRunNodeStatus::Failed,
        };
        return AdminEndpointProbeRunStatusNode {
            node_id,
            status,
            progress: Some(progress),
            current,
            error: None,
        };
    }

    if let Some(current) = current {
        if current.run_id != run_id {
            return AdminEndpointProbeRunStatusNode {
                node_id,
                status: AdminEndpointProbeRunNodeStatus::Busy,
                progress: None,
                current: Some(current),
                error: None,
            };
        }

        // Requested run is the current run, but snapshot lookup failed for some reason.
        return AdminEndpointProbeRunStatusNode {
            node_id,
            status: AdminEndpointProbeRunNodeStatus::Running,
            progress: Some(current),
            current: None,
            error: None,
        };
    }

    AdminEndpointProbeRunStatusNode {
        node_id,
        status: AdminEndpointProbeRunNodeStatus::NotFound,
        progress: None,
        current: None,
        error: None,
    }
}

async fn admin_get_endpoint_probe_run_status(
    Extension(state): Extension<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<AdminEndpointProbeRunStatusResponse>, ApiError> {
    if run_id.trim().is_empty() {
        return Err(ApiError::invalid_request("run_id is empty"));
    }

    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let local_node_id = state.cluster.node_id.clone();

    let client = state.mesh_client.clone();

    let mut tasks = Vec::new();
    for node in nodes {
        let node_id = node.node_id.clone();

        if node_id == local_node_id {
            let handle = state.endpoint_probe.clone();
            let run_id = run_id.clone();
            tasks.push(tokio::spawn(async move {
                let requested = handle
                    .run_snapshot(&run_id)
                    .await
                    .map(map_probe_run_snapshot);
                let current = handle
                    .current_run_snapshot()
                    .await
                    .map(map_probe_run_snapshot);
                map_node_status(&run_id, node_id, requested, current, None)
            }));
            continue;
        }

        let state = state.clone();
        let client = client.clone();
        let run_id = run_id.clone();

        tasks.push(tokio::spawn(async move {
            let resp = match send_mesh_internal_read(
                &state,
                &client,
                &node,
                format!("/api/admin/_internal/endpoint-probe/runs/{run_id}"),
                mesh::PEER_READ_FIRST_BYTE_BUDGET,
            )
            .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    return map_node_status(&run_id, node_id, None, None, Some(err.message));
                }
            };

            if !resp.status().is_success() {
                return map_node_status(
                    &run_id,
                    node_id,
                    None,
                    None,
                    Some(format!("http {}", resp.status())),
                );
            }

            match resp
                .json::<AdminInternalEndpointProbeRunStatusResponse>()
                .await
            {
                Ok(out) => map_node_status(&run_id, node_id, out.requested, out.current, None),
                Err(err) => map_node_status(&run_id, node_id, None, None, Some(err.to_string())),
            }
        }));
    }

    let mut nodes = Vec::new();
    for item in join_all(tasks).await.into_iter().flatten() {
        nodes.push(item);
    }
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

    let mut hour = None;
    let mut config_hash = None;
    for node in &nodes {
        if let Some(progress) = node.progress.as_ref() {
            hour = Some(progress.hour.clone());
            config_hash = Some(progress.config_hash.clone());
            break;
        }
    }

    let any_running = nodes
        .iter()
        .any(|n| matches!(n.status, AdminEndpointProbeRunNodeStatus::Running));
    let any_failed = nodes
        .iter()
        .any(|n| matches!(n.status, AdminEndpointProbeRunNodeStatus::Failed));
    let any_finished = nodes
        .iter()
        .any(|n| matches!(n.status, AdminEndpointProbeRunNodeStatus::Finished));
    let any_unknown = nodes
        .iter()
        .any(|n| matches!(n.status, AdminEndpointProbeRunNodeStatus::Unknown));

    let status = if any_running {
        AdminEndpointProbeRunOverallStatus::Running
    } else if any_failed {
        AdminEndpointProbeRunOverallStatus::Failed
    } else if any_finished {
        AdminEndpointProbeRunOverallStatus::Finished
    } else if any_unknown {
        AdminEndpointProbeRunOverallStatus::Unknown
    } else {
        AdminEndpointProbeRunOverallStatus::NotFound
    };

    Ok(Json(AdminEndpointProbeRunStatusResponse {
        run_id,
        status,
        hour,
        config_hash,
        nodes,
    }))
}

fn sse_json_event<T: Serialize>(event: &'static str, payload: &T) -> Event {
    match serde_json::to_string(payload) {
        Ok(data) => Event::default().event(event).data(data),
        Err(err) => Event::default().event("error").data(err.to_string()),
    }
}

async fn forward_local_endpoint_probe_run_events(
    handle: crate::endpoint_probe::EndpointProbeHandle,
    node_id: String,
    run_id: String,
    tx: mpsc::Sender<Event>,
) {
    let requested = handle.run_snapshot(&run_id).await;
    let current = handle.current_run_snapshot().await;

    let Some(initial) = requested.or_else(|| {
        current.and_then(|snapshot| {
            if snapshot.run_id == run_id {
                Some(snapshot)
            } else {
                None
            }
        })
    }) else {
        let _ = tx
            .send(sse_json_event(
                "not_found",
                &AdminEndpointProbeRunSseNotFound { node_id, run_id },
            ))
            .await;
        return;
    };

    let progress = map_probe_run_snapshot(initial.clone());
    if tx
        .send(sse_json_event(
            "progress",
            &AdminEndpointProbeRunSseNodeProgress {
                node_id: node_id.clone(),
                progress,
            },
        ))
        .await
        .is_err()
    {
        return;
    }

    if !matches!(
        initial.status,
        crate::endpoint_probe::EndpointProbeRunStatus::Running
    ) {
        return;
    }

    let mut rx = handle.subscribe();
    loop {
        if tx.is_closed() {
            return;
        }

        match rx.recv().await {
            Ok(crate::endpoint_probe::EndpointProbeEvent::RunSnapshot(snapshot)) => {
                if snapshot.run_id != run_id {
                    continue;
                }
                let progress = map_probe_run_snapshot(snapshot.clone());
                if tx
                    .send(sse_json_event(
                        "progress",
                        &AdminEndpointProbeRunSseNodeProgress {
                            node_id: node_id.clone(),
                            progress,
                        },
                    ))
                    .await
                    .is_err()
                {
                    return;
                }

                if !matches!(
                    snapshot.status,
                    crate::endpoint_probe::EndpointProbeRunStatus::Running
                ) {
                    return;
                }
            }
            Ok(crate::endpoint_probe::EndpointProbeEvent::EndpointSample {
                run_id: sample_run_id,
                hour,
                from_node_id,
                sample,
            }) => {
                if sample_run_id != run_id {
                    continue;
                }
                if tx
                    .send(sse_json_event(
                        "sample",
                        &AdminEndpointProbeRunSseEndpointSample {
                            node_id: from_node_id,
                            run_id: sample_run_id,
                            hour,
                            sample,
                        },
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                let _ = tx
                    .send(sse_json_event(
                        "lagged",
                        &AdminEndpointProbeRunSseLagged {
                            node_id: node_id.clone(),
                            run_id: run_id.clone(),
                            missed,
                        },
                    ))
                    .await;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return;
            }
        }
    }
}

async fn forward_remote_endpoint_probe_run_events(
    state: AppState,
    client: MeshAwareHttpClient,
    node: Node,
    run_id: String,
    tx: mpsc::Sender<Event>,
) {
    let node_id = node.node_id.clone();
    let resp = match send_mesh_internal_read(
        &state,
        &client,
        &node,
        format!("/api/admin/_internal/endpoint-probe/runs/{run_id}/events"),
        mesh::PEER_STREAM_FIRST_BYTE_BUDGET,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            let _ = tx
                .send(sse_json_event(
                    "node_error",
                    &AdminEndpointProbeRunSseNodeError {
                        node_id,
                        run_id,
                        error: err.message,
                    },
                ))
                .await;
            return;
        }
    };

    if !resp.status().is_success() {
        let _ = tx
            .send(sse_json_event(
                "node_error",
                &AdminEndpointProbeRunSseNodeError {
                    node_id,
                    run_id,
                    error: format!("http {}", resp.status()),
                },
            ))
            .await;
        return;
    }

    let mut buffer = String::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if tx.is_closed() {
            return;
        }

        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = tx
                    .send(sse_json_event(
                        "node_error",
                        &AdminEndpointProbeRunSseNodeError {
                            node_id,
                            run_id,
                            error: err.to_string(),
                        },
                    ))
                    .await;
                return;
            }
        };

        let chunk_text = String::from_utf8_lossy(bytes.as_ref()).replace("\r\n", "\n");
        buffer.push_str(&chunk_text);

        while let Some(split) = buffer.find("\n\n") {
            let frame = buffer[..split].to_string();
            buffer = buffer[split + 2..].to_string();

            let mut event_type: Option<String> = None;
            let mut data_lines: Vec<&str> = Vec::new();
            for line in frame.lines() {
                let line = line.trim_end_matches('\r');
                if line.starts_with(':') {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("event:") {
                    event_type = Some(rest.trim().to_string());
                    continue;
                }
                if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim_start());
                }
            }

            let Some(event_type) = event_type else {
                continue;
            };
            let data = data_lines.join("\n");
            if data.is_empty() {
                continue;
            }

            if tx
                .send(Event::default().event(event_type).data(data))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

async fn admin_stream_endpoint_probe_run_events(
    Extension(state): Extension<AppState>,
    Path(run_id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send>, ApiError> {
    if run_id.trim().is_empty() {
        return Err(ApiError::invalid_request("run_id is empty"));
    }

    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let node_ids: Vec<String> = nodes.iter().map(|n| n.node_id.clone()).collect();

    let hello = AdminEndpointProbeRunSseHello {
        run_id: run_id.clone(),
        connected_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        nodes: node_ids,
    };

    let mut initial_events = VecDeque::new();
    initial_events.push_back(sse_json_event("hello", &hello));

    let local_node_id = state.cluster.node_id.clone();
    let client = state.mesh_client.clone();

    let (tx, rx) = mpsc::channel::<Event>(512);

    for node in nodes {
        let node_id = node.node_id.clone();

        if node_id == local_node_id {
            let handle = state.endpoint_probe.clone();
            let tx = tx.clone();
            let run_id = run_id.clone();
            tokio::spawn(async move {
                forward_local_endpoint_probe_run_events(handle, node_id, run_id, tx).await;
            });
            continue;
        }

        let client = client.clone();
        let state_for_remote = state.clone();
        let tx = tx.clone();
        let run_id = run_id.clone();

        tokio::spawn(async move {
            forward_remote_endpoint_probe_run_events(state_for_remote, client, node, run_id, tx)
                .await;
        });
    }

    drop(tx);

    let out_stream = stream::unfold((initial_events, rx), |(mut initial, mut rx)| async move {
        if let Some(event) = initial.pop_front() {
            return Some((Ok(event), (initial, rx)));
        }

        let next = rx.recv().await?;
        Some((Ok(next), (initial, rx)))
    });

    Ok(Sse::new(out_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(10))
            .text("keepalive"),
    ))
}

async fn admin_internal_endpoint_probe_run(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<AdminInternalEndpointProbeRunRequest>,
) -> Result<Json<AdminInternalEndpointProbeRunResponse>, ApiError> {
    if req.run_id.trim().is_empty() {
        return Err(ApiError::invalid_request("run_id is empty"));
    }
    if req.hour.trim().is_empty() {
        return Err(ApiError::invalid_request("hour is empty"));
    }

    let local_hash = crate::endpoint_probe::probe_config_hash();
    if local_hash != req.config_hash {
        return Err(ApiError::conflict(format!(
            "probe config hash mismatch: expected {local_hash}, got {}",
            req.config_hash
        )));
    }

    let accepted = state
        .endpoint_probe
        .start_background(crate::endpoint_probe::EndpointProbeRunRequest {
            hour: req.hour.clone(),
            run_id: req.run_id.clone(),
            config_hash: req.config_hash.clone(),
            reason: "internal",
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(AdminInternalEndpointProbeRunResponse {
        accepted: accepted.accepted,
        already_running: accepted.already_running,
        run_id: req.run_id,
        hour: req.hour,
    }))
}

async fn admin_internal_endpoint_probe_run_status(
    Extension(state): Extension<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<AdminInternalEndpointProbeRunStatusResponse>, ApiError> {
    if run_id.trim().is_empty() {
        return Err(ApiError::invalid_request("run_id is empty"));
    }

    let requested = state
        .endpoint_probe
        .run_snapshot(&run_id)
        .await
        .map(map_probe_run_snapshot);
    let current = state
        .endpoint_probe
        .current_run_snapshot()
        .await
        .map(map_probe_run_snapshot);

    Ok(Json(AdminInternalEndpointProbeRunStatusResponse {
        requested_run_id: run_id,
        requested,
        current,
    }))
}

async fn admin_internal_endpoint_probe_run_events(
    Extension(state): Extension<AppState>,
    Path(run_id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>> + Send>, ApiError> {
    if run_id.trim().is_empty() {
        return Err(ApiError::invalid_request("run_id is empty"));
    }

    let node_id = state.cluster.node_id.clone();
    let handle = state.endpoint_probe.clone();

    let (tx, rx) = mpsc::channel::<Event>(512);
    tokio::spawn(async move {
        forward_local_endpoint_probe_run_events(handle, node_id, run_id, tx).await;
    });

    let out_stream = stream::unfold(rx, |mut rx| async move {
        let next = rx.recv().await?;
        Some((Ok(next), rx))
    });

    Ok(Sse::new(out_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(10))
            .text("keepalive"),
    ))
}

async fn admin_patch_endpoint_local(
    state: AppState,
    endpoint_id: String,
    req: PatchEndpointRequest,
) -> Result<Json<Endpoint>, ApiError> {
    let _xmux_guard = if let Some(xmux) = &req.mihomo_xmux {
        if let Some(xmux) = xmux {
            xmux.validate().map_err(ApiError::invalid_request)?;
        }
        join_capability::lock_xmux_settings_change(&state).await?
    } else {
        None
    };
    let (mut endpoint, nodes, endpoints) = {
        let store = state.store.lock().await;
        let endpoint = store
            .get_endpoint(&endpoint_id)
            .ok_or_else(|| ApiError::not_found(format!("endpoint not found: {endpoint_id}")))?;
        (endpoint, store.list_nodes(), store.list_endpoints())
    };
    let expected = endpoint.clone();

    let desired_node_id = match req.node_id {
        None => endpoint.node_id.clone(),
        Some(None) => {
            return Err(ApiError::invalid_request("node_id cannot be null"));
        }
        Some(Some(node_id)) => {
            if node_id.trim().is_empty() {
                return Err(ApiError::invalid_request("node_id is empty"));
            }
            if !nodes.iter().any(|n| n.node_id == node_id) {
                return Err(ApiError::invalid_request(format!(
                    "node not found: {node_id}"
                )));
            }
            node_id
        }
    };

    let desired_port = req.port.unwrap_or(endpoint.port);
    let node_changed = desired_node_id != endpoint.node_id;
    let desired_transports = crate::domain::endpoint_transports(&endpoint.kind);
    if endpoints.iter().any(|e| {
        e.endpoint_id != endpoint.endpoint_id
            && e.node_id == desired_node_id
            && e.port == desired_port
            && crate::domain::endpoint_transports(&e.kind)
                .iter()
                .any(|transport| desired_transports.contains(transport))
    }) {
        return Err(ApiError::conflict(format!(
            "endpoint port conflict on target node: node_id={desired_node_id} port={desired_port}"
        )));
    }

    endpoint.node_id = desired_node_id;
    endpoint.port = desired_port;

    match endpoint.kind {
        EndpointKind::VlessRealityVisionTcp => {
            let had_mihomo_smux = endpoint.meta.get("mihomo_smux").is_some();
            let mihomo_smux_was_omitted = req.mihomo_smux.is_none();
            let transport_was_omitted = req.transport.is_none();
            let mut meta: VlessRealityVisionTcpEndpointMeta =
                serde_json::from_value(endpoint.meta.clone())
                    .map_err(|e| ApiError::internal(e.to_string()))?;

            if let Some(reality) = req.reality {
                if meta.managed_default {
                    return Err(ApiError::invalid_request(
                        "managed VLESS reality is system-managed",
                    ));
                }
                let Some(reality) = reality else {
                    return Err(ApiError::invalid_request(
                        "reality cannot be null for vless endpoints",
                    ));
                };
                meta.reality = crate::protocol::RealityConfig {
                    dest: reality.dest,
                    server_names: reality.server_names,
                    server_names_source: reality.server_names_source,
                    fingerprint: reality.fingerprint,
                };
            }
            if let Some(canary_upstream) = req.canary_upstream {
                if !meta.managed_default {
                    return Err(ApiError::invalid_request(
                        "canary_upstream is only editable on managed VLESS endpoints",
                    ));
                }
                meta.canary_upstream = canary_upstream.map(|mut upstream| {
                    upstream.url = upstream.url.trim().to_string();
                    upstream
                });
            }
            if let Some(accepted_authorities) = req.accepted_authorities {
                if !meta.managed_default {
                    return Err(ApiError::invalid_request(
                        "accepted_authorities is only editable on managed VLESS endpoints",
                    ));
                }
                meta.accepted_authorities =
                    normalize_accepted_authorities(accepted_authorities.as_deref().unwrap_or(&[]))
                        .map_err(|(reason, authority)| {
                            ApiError::invalid_request(format!(
                                "invalid accepted_authority: {authority} ({reason})"
                            ))
                        })?;
            }
            if let Some(mihomo_smux) = req.mihomo_smux {
                let Some(mihomo_smux) = mihomo_smux else {
                    return Err(ApiError::invalid_request("mihomo_smux cannot be null"));
                };
                mihomo_smux.validate().map_err(ApiError::invalid_request)?;
                meta.mihomo_smux = mihomo_smux;
            }
            if let Some(transport) = req.transport {
                let Some(transport) = transport else {
                    return Err(ApiError::invalid_request("transport cannot be null"));
                };
                meta.transport = transport;
            }
            if let Some(xmux) = req.mihomo_xmux {
                meta.mihomo_xmux = xmux.filter(|value| *value != Default::default());
            }
            if meta.managed_default {
                let desired_node = nodes
                    .iter()
                    .find(|node| node.node_id == endpoint.node_id)
                    .ok_or_else(|| ApiError::invalid_request("node not found"))?;
                meta.reality = managed_vless_reality_for_node(
                    &state,
                    desired_node,
                    &meta.reality.fingerprint,
                )?;
            }

            let ingress_owner = endpoint.meta.get("ingress_owner").cloned();
            endpoint.meta =
                serde_json::to_value(meta).map_err(|e| ApiError::internal(e.to_string()))?;
            endpoint
                .meta
                .as_object_mut()
                .expect("serialized VLESS metadata is an object")
                .insert(
                    "ingress_owner".into(),
                    ingress_owner.unwrap_or_else(|| serde_json::json!("xray")),
                );
            if mihomo_smux_was_omitted && !had_mihomo_smux {
                endpoint
                    .meta
                    .as_object_mut()
                    .expect("serialized VLESS metadata is an object")
                    .remove("mihomo_smux");
            }
            if transport_was_omitted {
                let object = endpoint
                    .meta
                    .as_object_mut()
                    .expect("serialized VLESS metadata is an object");
                if object.get("transport") == Some(&serde_json::Value::String("vision_tcp".into()))
                {
                    object.remove("transport");
                }
            }
        }
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
            if req.mihomo_xmux.is_some() {
                return Err(ApiError::invalid_request(
                    "mihomo_xmux is only supported for vless endpoints",
                ));
            }
            if req.transport.is_some() {
                return Err(ApiError::invalid_request(
                    "transport is only supported for vless endpoints",
                ));
            }
            if req.reality.is_some() {
                return Err(ApiError::invalid_request(
                    "ss2022 endpoints only support port updates",
                ));
            }
            if req.canary_upstream.is_some() {
                return Err(ApiError::invalid_request(
                    "canary_upstream is only supported for vless endpoints",
                ));
            }
            if req.accepted_authorities.is_some() {
                return Err(ApiError::invalid_request(
                    "accepted_authorities is only supported for managed vless endpoints",
                ));
            }
            if let Some(mihomo_smux) = req.mihomo_smux {
                let Some(mihomo_smux) = mihomo_smux else {
                    return Err(ApiError::invalid_request("mihomo_smux cannot be null"));
                };
                mihomo_smux.validate().map_err(ApiError::invalid_request)?;
                let mut meta: crate::protocol::Ss2022EndpointMeta =
                    serde_json::from_value(endpoint.meta.clone())
                        .map_err(|e| ApiError::internal(e.to_string()))?;
                meta.mihomo_smux = mihomo_smux;
                endpoint.meta =
                    serde_json::to_value(meta).map_err(|e| ApiError::internal(e.to_string()))?;
            }
        }
        EndpointKind::Hysteria2 => {
            if req.reality.is_some()
                || req.canary_upstream.is_some()
                || req.accepted_authorities.is_some()
                || req.mihomo_smux.is_some()
                || req.mihomo_xmux.is_some()
                || req.transport.is_some()
            {
                return Err(ApiError::invalid_request(concat!(
                    "hysteria2 endpoints support only port, tls_mode, advertise_host, obfs, ",
                    "bandwidth, masquerade, ports and hop_interval updates"
                )));
            }
            let mut meta: crate::protocol::Hysteria2EndpointMeta =
                serde_json::from_value(endpoint.meta.clone())
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            let target_node = nodes
                .iter()
                .find(|node| node.node_id == endpoint.node_id)
                .cloned()
                .ok_or_else(|| ApiError::invalid_request("node not found"))?;
            if node_changed {
                join_capability::require_hysteria2_ingress_on_node(&state, &target_node).await?;
            }
            let next_tls_mode = req.tls_mode.unwrap_or(meta.tls_mode);
            if next_tls_mode != meta.tls_mode
                || (node_changed && next_tls_mode == crate::protocol::Hysteria2TlsMode::SelfSigned)
            {
                match next_tls_mode {
                    crate::protocol::Hysteria2TlsMode::Managed => {
                        meta.cert_pin_sha256 = None;
                        meta.cert_pem = None;
                    }
                    crate::protocol::Hysteria2TlsMode::SelfSigned => {
                        let (cert, pin) =
                            endpoint_create::issue_hysteria2_self_signed(&state, &target_node)
                                .await?;
                        meta.cert_pin_sha256 = Some(pin);
                        meta.cert_pem = Some(cert);
                    }
                }
                meta.tls_mode = next_tls_mode;
            }
            if let Some(enabled) = req.obfs_enabled {
                if enabled && meta.obfs_password.is_none() {
                    meta.obfs_password = Some(crate::protocol::generate_hysteria2_obfs_password());
                } else if !enabled {
                    meta.obfs_password = None;
                }
            }
            if let Some(advertise_host) = req.advertise_host {
                meta.advertise_host = advertise_host
                    .as_deref()
                    .map(crate::protocol::normalize_hysteria2_advertise_host)
                    .transpose()
                    .map_err(ApiError::invalid_request)?
                    .flatten();
            }
            if let Some(bandwidth) = req.bandwidth {
                meta.bandwidth = bandwidth;
            }
            if let Some(masquerade) = req.masquerade {
                meta.masquerade = masquerade;
            }
            if let Some(ports) = req.ports {
                meta.ports = ports;
            }
            if let Some(hop_interval_secs) = req.hop_interval_secs {
                meta.hop_interval_secs = hop_interval_secs;
            }
            if let Some(ports) = meta.ports
                && (ports.start > ports.end
                    || ports.start < 1024
                    || ports.end - ports.start >= xp_proxy_core::control::HYSTERIA2_MAX_HOP_PORTS)
            {
                return Err(ApiError::invalid_request("invalid hysteria2 port range"));
            }
            if meta.hop_interval_secs < 5 {
                return Err(ApiError::invalid_request(
                    "hysteria2 hop interval must be at least 5 seconds",
                ));
            }
            match meta.masquerade.mode {
                crate::protocol::Hysteria2MasqueradeMode::Proxy => {
                    let target = meta.masquerade.target.trim();
                    if !target.is_empty()
                        && !target.starts_with("http://")
                        && !target.starts_with("https://")
                        && !target.starts_with("unix://")
                    {
                        return Err(ApiError::invalid_request(
                            "hysteria2 masquerade proxy must be an http, https or unix URL",
                        ));
                    }
                }
                crate::protocol::Hysteria2MasqueradeMode::File => {
                    if meta.masquerade.target.trim().is_empty() {
                        return Err(ApiError::invalid_request(
                            "hysteria2 masquerade file dir must not be empty",
                        ));
                    }
                }
                crate::protocol::Hysteria2MasqueradeMode::String => {
                    if !(200..=599).contains(&meta.masquerade.status)
                        || meta.masquerade.status == 233
                    {
                        return Err(ApiError::invalid_request(
                            "hysteria2 masquerade status must be 200..=599 and not 233",
                        ));
                    }
                }
                crate::protocol::Hysteria2MasqueradeMode::NotFound => {}
            }
            endpoint.meta =
                serde_json::to_value(meta).map_err(|e| ApiError::internal(e.to_string()))?;
        }
    }

    let _ = raft_write(
        &state,
        crate::state::DesiredStateCommand::UpsertEndpoint {
            endpoint: endpoint.clone(),
            expected: Some(expected),
        },
    )
    .await?;
    state.reconcile.request_full();
    Ok(Json(public_endpoint(endpoint)))
}

fn managed_vless_reality_for_node(
    state: &AppState,
    node: &Node,
    fingerprint: &str,
) -> Result<crate::protocol::RealityConfig, ApiError> {
    let access_host = node.access_host.trim().trim_end_matches('.');
    crate::protocol::validate_reality_server_name(access_host).map_err(|reason| {
        ApiError::invalid_request(format!(
            "node access_host is invalid for managed VLESS SNI: node_id={} reason={reason}",
            node.node_id
        ))
    })?;
    Ok(crate::protocol::RealityConfig {
        dest: state.config.vless_canary_bind.to_string(),
        server_names: vec![access_host.to_string()],
        server_names_source: RealityServerNamesSource::Manual,
        fingerprint: fingerprint.to_string(),
    })
}

async fn admin_delete_endpoint(
    Extension(state): Extension<AppState>,
    Path(endpoint_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let tag = {
        let store = state.store.lock().await;
        let endpoint = store
            .get_endpoint(&endpoint_id)
            .ok_or_else(|| ApiError::not_found(format!("endpoint not found: {endpoint_id}")))?;
        endpoint.tag
    };

    let out = raft_write(
        &state,
        crate::state::DesiredStateCommand::DeleteEndpoint {
            endpoint_id: endpoint_id.clone(),
        },
    )
    .await?;
    let crate::state::DesiredStateApplyResult::EndpointDeleted { deleted } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    if !deleted {
        return Err(ApiError::not_found(format!(
            "endpoint not found: {endpoint_id}"
        )));
    }
    state.reconcile.request_remove_inbound(tag);
    state.reconcile.request_full();
    Ok(StatusCode::NO_CONTENT)
}

async fn admin_list_reality_domains(
    Extension(state): Extension<AppState>,
) -> Result<Json<Items<RealityDomain>>, ApiError> {
    let store = state.store.lock().await;
    Ok(Json(Items {
        items: store.list_reality_domains(),
    }))
}

async fn admin_create_reality_domain(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<CreateRealityDomainRequest>,
) -> Result<Json<RealityDomain>, ApiError> {
    let domain = RealityDomain {
        domain_id: crate::id::new_ulid_string(),
        server_name: req.server_name,
        disabled_node_ids: req.disabled_node_ids,
    };

    let _ = raft_write(
        &state,
        DesiredStateCommand::CreateRealityDomain {
            domain: domain.clone(),
        },
    )
    .await?;
    state.reconcile.request_full();
    Ok(Json(domain))
}

async fn admin_patch_reality_domain(
    Extension(state): Extension<AppState>,
    Path(domain_id): Path<String>,
    ApiJson(req): ApiJson<PatchRealityDomainRequest>,
) -> Result<Json<RealityDomain>, ApiError> {
    let _ = raft_write(
        &state,
        DesiredStateCommand::PatchRealityDomain {
            domain_id: domain_id.clone(),
            server_name: req.server_name,
            disabled_node_ids: req.disabled_node_ids,
        },
    )
    .await?;
    state.reconcile.request_full();

    let store = state.store.lock().await;
    let domain = store
        .get_reality_domain(&domain_id)
        .ok_or_else(|| ApiError::not_found(format!("reality domain not found: {domain_id}")))?;
    Ok(Json(domain))
}

async fn admin_delete_reality_domain(
    Extension(state): Extension<AppState>,
    Path(domain_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let _ = raft_write(
        &state,
        DesiredStateCommand::DeleteRealityDomain { domain_id },
    )
    .await?;
    state.reconcile.request_full();
    Ok(StatusCode::NO_CONTENT)
}

async fn admin_reorder_reality_domains(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<ReorderRealityDomainsRequest>,
) -> Result<StatusCode, ApiError> {
    let _ = raft_write(
        &state,
        DesiredStateCommand::ReorderRealityDomains {
            domain_ids: req.domain_ids,
        },
    )
    .await?;
    state.reconcile.request_full();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct RotateShortIdResponse {
    endpoint_id: String,
    active_short_id: String,
    short_ids: Vec<String>,
}

async fn admin_rotate_short_id(
    Extension(state): Extension<AppState>,
    Path(endpoint_id): Path<String>,
) -> Result<Json<RotateShortIdResponse>, ApiError> {
    let (cmd, out) = {
        let store = state.store.lock().await;

        let endpoint = store
            .get_endpoint(&endpoint_id)
            .ok_or_else(|| ApiError::not_found(format!("endpoint not found: {endpoint_id}")))?;

        if endpoint.kind != EndpointKind::VlessRealityVisionTcp {
            return Err(ApiError::invalid_request(
                "rotate-shortid is only supported for vless_reality_vision_tcp endpoints",
            ));
        }

        let mut rng = rand::rngs::OsRng;
        store
            .build_rotate_vless_reality_short_id_command(&endpoint_id, &mut rng)?
            .ok_or_else(|| ApiError::not_found(format!("endpoint not found: {endpoint_id}")))?
    };

    let _ = raft_write(&state, cmd).await?;
    state.reconcile.request_rebuild_inbound(endpoint_id.clone());

    Ok(Json(RotateShortIdResponse {
        endpoint_id,
        active_short_id: out.active_short_id,
        short_ids: out.short_ids,
    }))
}

fn endpoint_canary_probe_url(node: &Node, endpoint: &Endpoint) -> Result<String, ApiError> {
    let host = node.access_host.trim().trim_end_matches('.');
    if host.is_empty() {
        return Err(ApiError::invalid_request(format!(
            "node access_host is empty: node_id={}",
            node.node_id
        )));
    }
    if crate::endpoint_probe::is_loopback_host(host) {
        return Err(ApiError::invalid_request(format!(
            "loopback access_host is not allowed for managed VLESS canary probe: node_id={}",
            node.node_id
        )));
    }
    let authority = if endpoint.port == 443 {
        host.to_string()
    } else {
        format!("{host}:{}", endpoint.port)
    };
    Ok(format!("https://{authority}/generate_204"))
}

async fn run_endpoint_canary_probe_url(
    client: &reqwest::Client,
    node_id: &str,
    url: String,
) -> AdminEndpointCanaryProbeNode {
    let checked_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let started = StdInstant::now();
    let request = client.get(&url).header(header::ACCEPT, "*/*");
    let result = tokio::time::timeout(Duration::from_secs(5), request.send()).await;
    let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;

    match result {
        Ok(Ok(response)) => {
            let status = response.status();
            let ok = status == StatusCode::NO_CONTENT;
            AdminEndpointCanaryProbeNode {
                node_id: node_id.to_string(),
                ok,
                status: Some(status.as_u16()),
                latency_ms,
                error: if ok {
                    None
                } else {
                    Some(format!("expected 204, got {}", status.as_u16()))
                },
                checked_at,
            }
        }
        Ok(Err(err)) => AdminEndpointCanaryProbeNode {
            node_id: node_id.to_string(),
            ok: false,
            status: err.status().map(|status| status.as_u16()),
            latency_ms,
            error: Some(err.to_string()),
            checked_at,
        },
        Err(_) => AdminEndpointCanaryProbeNode {
            node_id: node_id.to_string(),
            ok: false,
            status: None,
            latency_ms,
            error: Some("timeout".to_string()),
            checked_at,
        },
    }
}

fn endpoint_canary_probe_error_node(
    node_id: String,
    status: Option<u16>,
    latency_ms: u32,
    error: impl Into<String>,
) -> AdminEndpointCanaryProbeNode {
    AdminEndpointCanaryProbeNode {
        node_id,
        ok: false,
        status,
        latency_ms,
        error: Some(error.into()),
        checked_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    }
}

fn build_endpoint_canary_probe_client() -> Result<reqwest::Client, ApiError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .user_agent(format!("xp/{} canary-probe", crate::version::VERSION))
        .build()
        .map_err(|e| ApiError::internal(format!("build canary probe client: {e}")))
}

async fn admin_internal_endpoint_canary_probe(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    ApiJson(req): ApiJson<AdminInternalEndpointCanaryProbeRequest>,
) -> Result<Json<AdminEndpointCanaryProbeNode>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    if req.endpoint_id.trim().is_empty() {
        return Err(ApiError::invalid_request("endpoint_id is required"));
    }
    if req.url.trim().is_empty() {
        return Err(ApiError::invalid_request("url is required"));
    }
    let client = build_endpoint_canary_probe_client()?;
    Ok(Json(
        run_endpoint_canary_probe_url(&client, &state.cluster.node_id, req.url).await,
    ))
}

async fn admin_probe_endpoint_canary(
    Extension(state): Extension<AppState>,
    Path(endpoint_id): Path<String>,
) -> Result<Json<AdminEndpointCanaryProbeResponse>, ApiError> {
    let (endpoint, node, nodes, meta) = {
        let store = state.store.lock().await;
        let endpoint = store
            .get_endpoint(&endpoint_id)
            .ok_or_else(|| ApiError::not_found(format!("endpoint not found: {endpoint_id}")))?;
        if endpoint.kind != EndpointKind::VlessRealityVisionTcp {
            return Err(ApiError::invalid_request(
                "canary probe is only supported for vless_reality_vision_tcp endpoints",
            ));
        }
        let meta: VlessRealityVisionTcpEndpointMeta = serde_json::from_value(endpoint.meta.clone())
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if !meta.managed_default {
            return Err(ApiError::invalid_request(
                "canary probe is only supported for managed VLESS endpoints",
            ));
        }
        let node = store
            .get_node(&endpoint.node_id)
            .ok_or_else(|| ApiError::not_found(format!("node not found: {}", endpoint.node_id)))?;
        let nodes = store.list_nodes();
        (endpoint, node, nodes, meta)
    };
    let _ = meta;
    let url = endpoint_canary_probe_url(&node, &endpoint)?;

    let local_node_id = state.cluster.node_id.clone();
    let cluster_client = state.mesh_client.clone();

    let mut tasks = Vec::new();
    for node in nodes {
        let node_id = node.node_id.clone();
        let req_body = AdminInternalEndpointCanaryProbeRequest {
            endpoint_id: endpoint.endpoint_id.clone(),
            url: url.clone(),
        };

        if node_id == local_node_id {
            tasks.push(tokio::spawn(async move {
                match build_endpoint_canary_probe_client() {
                    Ok(client) => {
                        run_endpoint_canary_probe_url(&client, &node_id, req_body.url).await
                    }
                    Err(err) => endpoint_canary_probe_error_node(
                        node_id,
                        None,
                        0,
                        format!("build local client: {err:?}"),
                    ),
                }
            }));
            continue;
        }

        let state = state.clone();
        let client = cluster_client.clone();
        let body = serde_json::to_vec(&req_body).expect("serialize canary probe request");

        tasks.push(tokio::spawn(async move {
            let started = StdInstant::now();
            let resp = match send_mesh_internal_request(
                &state,
                &client,
                &node,
                Method::POST,
                "/api/admin/_internal/endpoint-canary-probe".to_string(),
                body,
                Some("application/json".to_string()),
                Duration::from_secs(8),
                false,
                crate::id::new_ulid_string(),
            )
            .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                    return endpoint_canary_probe_error_node(
                        node_id,
                        None,
                        latency_ms,
                        err.message,
                    );
                }
            };
            let latency_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;

            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let error = if body.trim().is_empty() {
                    format!("dispatch http {}", status.as_u16())
                } else {
                    format!("dispatch http {}: {body}", status.as_u16())
                };
                return endpoint_canary_probe_error_node(
                    node_id,
                    Some(status.as_u16()),
                    latency_ms,
                    error,
                );
            }

            match resp.json::<AdminEndpointCanaryProbeNode>().await {
                Ok(out) => out,
                Err(err) => {
                    endpoint_canary_probe_error_node(node_id, None, latency_ms, err.to_string())
                }
            }
        }));
    }

    let mut nodes = Vec::new();
    for item in join_all(tasks).await.into_iter().flatten() {
        nodes.push(item);
    }
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));

    Ok(Json(AdminEndpointCanaryProbeResponse {
        endpoint_id: endpoint.endpoint_id,
        url,
        nodes,
    }))
}

async fn admin_create_user(
    Extension(state): Extension<AppState>,
    ApiJson(req): ApiJson<CreateUserRequest>,
) -> Result<Json<User>, ApiError> {
    let user = {
        let store = state.store.lock().await;
        store.build_user(req.display_name, req.quota_reset)?
    };
    let _ = raft_write(
        &state,
        crate::state::DesiredStateCommand::UpsertUser { user: user.clone() },
    )
    .await?;
    Ok(Json(user))
}

async fn admin_list_users(
    Extension(state): Extension<AppState>,
) -> Result<Json<Items<User>>, ApiError> {
    let store = state.store.lock().await;
    Ok(Json(Items {
        items: store.list_users(),
    }))
}

async fn admin_get_user(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<User>, ApiError> {
    let store = state.store.lock().await;
    let user = store
        .get_user(&user_id)
        .ok_or_else(|| ApiError::not_found(format!("user not found: {user_id}")))?;
    Ok(Json(user))
}

async fn admin_patch_user(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    ApiJson(req): ApiJson<PatchUserRequest>,
) -> Result<Json<User>, ApiError> {
    let mut user = {
        let store = state.store.lock().await;
        store
            .get_user(&user_id)
            .ok_or_else(|| ApiError::not_found(format!("user not found: {user_id}")))?
    };

    if let Some(display_name) = req.display_name {
        let Some(display_name) = display_name else {
            return Err(ApiError::invalid_request("display_name cannot be null"));
        };
        user.display_name = display_name;
    }
    if let Some(priority_tier) = req.priority_tier {
        user.priority_tier = priority_tier;
    }
    if let Some(quota_reset) = req.quota_reset {
        user.quota_reset = quota_reset;
    }

    let _ = raft_write(
        &state,
        crate::state::DesiredStateCommand::UpsertUser { user: user.clone() },
    )
    .await?;
    Ok(Json(user))
}

async fn admin_delete_user(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let _deletion_guard = state.node_history.lock_user_deletion().await;
    // A follower's local snapshot can be behind the leader. Do not misreport an absent user
    // until a leader has confirmed a quorum-backed view.
    let local_user_missing = {
        let store = state.store.lock().await;
        store.get_user(&user_id).is_none()
    };
    if local_user_missing
        && !matches!(
            tokio::time::timeout(Duration::from_secs(3), state.raft.ensure_linearizable()).await,
            Ok(Ok(()))
        )
    {
        return Err(ApiError::new(
            "user_deletion_state_unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
            "user state is not yet confirmed; retry on the current leader",
        )
        .with_detail("retryable", true));
    }
    // The local state lock orders the durable preparation before any committed deletion can
    // become visible here. A prepared operation never removes history on its own.
    {
        let store = state.store.lock().await;
        if store.get_user(&user_id).is_none() {
            return Err(ApiError::not_found(format!("user not found: {user_id}")));
        }
        let destinations = store
            .list_nodes()
            .into_iter()
            .filter(|node| node.node_id != state.cluster.node_id)
            .map(|node| node.node_id)
            .collect::<Vec<_>>();
        state
            .node_history
            .prepare_user_deletion(&user_id, &destinations)
            .await
            .map_err(|error| ApiError::internal(format!("prepare history deletion: {error}")))?;
    }
    let out = raft_write(
        &state,
        crate::state::DesiredStateCommand::DeleteUser {
            user_id: user_id.clone(),
        },
    )
    .await
    .map_err(|error| {
        tracing::warn!(
            code = error.code,
            status = %error.status,
            "prepared user deletion awaits Raft"
        );
        ApiError::new(
            "user_deletion_pending",
            StatusCode::SERVICE_UNAVAILABLE,
            "user deletion is prepared and will retry when Raft is available",
        )
        .with_detail("retryable", true)
    })?;
    let crate::state::DesiredStateApplyResult::UserDeleted { .. } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    // A recovery worker may already have applied this prepared deletion.
    {
        let store = state.store.lock().await;
        state
            .node_history
            .activate_user_deletion_for_membership(&user_id, &store, &state.cluster.node_id)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "prepared user history deletion awaits storage");
                ApiError::new(
                    "user_deletion_pending",
                    StatusCode::SERVICE_UNAVAILABLE,
                    "user deletion is committed and history cleanup will retry",
                )
                .with_detail("retryable", true)
            })?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct ResetTokenResponse {
    subscription_token: String,
}

async fn admin_reset_user_token(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<ResetTokenResponse>, ApiError> {
    let subscription_token = format!("sub_{}", crate::id::new_ulid_string());
    let out = raft_write(
        &state,
        crate::state::DesiredStateCommand::ResetUserSubscriptionToken {
            user_id: user_id.clone(),
            subscription_token: subscription_token.clone(),
        },
    )
    .await?;
    let crate::state::DesiredStateApplyResult::UserTokenReset { applied } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };
    if !applied {
        return Err(ApiError::not_found(format!("user not found: {user_id}")));
    }
    Ok(Json(ResetTokenResponse { subscription_token }))
}

async fn admin_list_user_node_quotas(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Items<UserNodeQuota>>, ApiError> {
    let store = state.store.lock().await;
    let items = store.list_user_node_quotas(&user_id)?;
    Ok(Json(Items { items }))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminUserNodeWeightItem {
    node_id: String,
    weight: u16,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AdminQuotaPolicyWeightRowSource {
    Explicit,
    ImplicitZero,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AdminQuotaPolicyGlobalWeightRowSource {
    Explicit,
    ImplicitDefault,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminQuotaPolicyNodeWeightRow {
    user_id: String,
    display_name: String,
    priority_tier: crate::domain::UserPriorityTier,
    endpoint_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored_weight: Option<u16>,
    editor_weight: u16,
    source: AdminQuotaPolicyWeightRowSource,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminQuotaPolicyGlobalWeightRow {
    user_id: String,
    display_name: String,
    priority_tier: crate::domain::UserPriorityTier,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored_weight: Option<u16>,
    editor_weight: u16,
    source: AdminQuotaPolicyGlobalWeightRowSource,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminQuotaPolicyNodePolicy {
    node_id: String,
    inherit_global: bool,
}

async fn admin_list_quota_policy_node_weight_rows(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<Items<AdminQuotaPolicyNodeWeightRow>>, ApiError> {
    let store = state.store.lock().await;
    if store.get_node(&node_id).is_none() {
        return Err(ApiError::not_found(format!("node not found: {node_id}")));
    }

    let mut rows: Vec<AdminQuotaPolicyNodeWeightRow> = Vec::new();
    for (user_id, endpoint_ids) in store.list_node_users_with_endpoint_ids(&node_id) {
        let Some(user) = store.get_user(&user_id) else {
            continue;
        };
        let stored_weight = store.get_user_node_weight(&user_id, &node_id);
        rows.push(AdminQuotaPolicyNodeWeightRow {
            user_id,
            display_name: user.display_name,
            priority_tier: user.priority_tier,
            endpoint_ids,
            stored_weight,
            editor_weight: stored_weight.unwrap_or(0),
            source: if stored_weight.is_some() {
                AdminQuotaPolicyWeightRowSource::Explicit
            } else {
                AdminQuotaPolicyWeightRowSource::ImplicitZero
            },
        });
    }
    rows.sort_by(|a, b| {
        b.editor_weight
            .cmp(&a.editor_weight)
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    Ok(Json(Items { items: rows }))
}

async fn admin_list_quota_policy_global_weight_rows(
    Extension(state): Extension<AppState>,
) -> Result<Json<Items<AdminQuotaPolicyGlobalWeightRow>>, ApiError> {
    let store = state.store.lock().await;
    let mut rows: Vec<AdminQuotaPolicyGlobalWeightRow> = store
        .list_users()
        .into_iter()
        .map(|user| {
            let stored_weight = store.get_user_global_weight(&user.user_id);
            AdminQuotaPolicyGlobalWeightRow {
                user_id: user.user_id,
                display_name: user.display_name,
                priority_tier: user.priority_tier,
                stored_weight,
                editor_weight: stored_weight
                    .unwrap_or(crate::quota_policy::DEFAULT_USER_NODE_WEIGHT),
                source: if stored_weight.is_some() {
                    AdminQuotaPolicyGlobalWeightRowSource::Explicit
                } else {
                    AdminQuotaPolicyGlobalWeightRowSource::ImplicitDefault
                },
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.editor_weight
            .cmp(&a.editor_weight)
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    Ok(Json(Items { items: rows }))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminQuotaPolicyGlobalWeightRowWriteResponse {
    user_id: String,
    weight: u16,
}

#[derive(Debug, Deserialize)]
struct PutQuotaPolicyGlobalWeightRowRequest {
    weight: u16,
}

async fn admin_put_quota_policy_global_weight_row(
    Extension(state): Extension<AppState>,
    maybe_internal: Option<Extension<InternalSignatureAuth>>,
    Path(user_id): Path<String>,
    ApiJson(req): ApiJson<PutQuotaPolicyGlobalWeightRowRequest>,
) -> Result<Json<AdminQuotaPolicyGlobalWeightRowWriteResponse>, ApiError> {
    let old_weight = {
        let store = state.store.lock().await;
        store.get_user_global_weight(&user_id)
    };

    let _ = raft_write(
        &state,
        DesiredStateCommand::SetUserGlobalWeight {
            user_id: user_id.clone(),
            weight: req.weight,
        },
    )
    .await?;

    tracing::info!(
        event = "admin_set_user_global_weight",
        actor = if maybe_internal.is_some() {
            "internal_signature"
        } else {
            "admin_token"
        },
        user_id = %user_id,
        old_weight = ?old_weight,
        new_weight = req.weight,
        changed = old_weight != Some(req.weight),
        at = %Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    );

    Ok(Json(AdminQuotaPolicyGlobalWeightRowWriteResponse {
        user_id,
        weight: req.weight,
    }))
}

async fn admin_get_quota_policy_node_policy(
    Extension(state): Extension<AppState>,
    Path(node_id): Path<String>,
) -> Result<Json<AdminQuotaPolicyNodePolicy>, ApiError> {
    let store = state.store.lock().await;
    if store.get_node(&node_id).is_none() {
        return Err(ApiError::not_found(format!("node not found: {node_id}")));
    }
    let policy = store.node_weight_policy_config(&node_id);
    Ok(Json(AdminQuotaPolicyNodePolicy {
        node_id,
        inherit_global: policy.inherit_global,
    }))
}

#[derive(Debug, Deserialize)]
struct PutQuotaPolicyNodePolicyRequest {
    inherit_global: bool,
}

async fn admin_put_quota_policy_node_policy(
    Extension(state): Extension<AppState>,
    maybe_internal: Option<Extension<InternalSignatureAuth>>,
    Path(node_id): Path<String>,
    ApiJson(req): ApiJson<PutQuotaPolicyNodePolicyRequest>,
) -> Result<Json<AdminQuotaPolicyNodePolicy>, ApiError> {
    let old_inherit_global = {
        let store = state.store.lock().await;
        if store.get_node(&node_id).is_none() {
            return Err(ApiError::not_found(format!("node not found: {node_id}")));
        }
        store.is_node_weight_inherit_global(&node_id)
    };

    let _ = raft_write(
        &state,
        DesiredStateCommand::SetNodeWeightPolicy {
            node_id: node_id.clone(),
            inherit_global: req.inherit_global,
        },
    )
    .await?;

    tracing::info!(
        event = "admin_set_node_weight_policy",
        actor = if maybe_internal.is_some() {
            "internal_signature"
        } else {
            "admin_token"
        },
        node_id = %node_id,
        old_inherit_global = old_inherit_global,
        new_inherit_global = req.inherit_global,
        changed = old_inherit_global != req.inherit_global,
        at = %Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    );

    Ok(Json(AdminQuotaPolicyNodePolicy {
        node_id,
        inherit_global: req.inherit_global,
    }))
}

async fn admin_list_user_node_weights(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Items<AdminUserNodeWeightItem>>, ApiError> {
    let store = state.store.lock().await;
    let items = store
        .list_user_node_weights(&user_id)?
        .into_iter()
        .map(|(node_id, weight)| AdminUserNodeWeightItem { node_id, weight })
        .collect();
    Ok(Json(Items { items }))
}

#[derive(Debug, Deserialize)]
struct PutUserNodeWeightRequest {
    weight: u16,
}

async fn admin_put_user_node_weight(
    Extension(state): Extension<AppState>,
    maybe_internal: Option<Extension<InternalSignatureAuth>>,
    Path((user_id, node_id)): Path<(String, String)>,
    ApiJson(req): ApiJson<PutUserNodeWeightRequest>,
) -> Result<Json<AdminUserNodeWeightItem>, ApiError> {
    let old_weight = {
        let store = state.store.lock().await;
        store.get_user_node_weight(&user_id, &node_id)
    };

    let _ = raft_write(
        &state,
        DesiredStateCommand::SetUserNodeWeight {
            user_id: user_id.clone(),
            node_id: node_id.clone(),
            weight: req.weight,
        },
    )
    .await?;

    tracing::info!(
        event = "admin_set_user_node_weight",
        actor = if maybe_internal.is_some() {
            "internal_signature"
        } else {
            "admin_token"
        },
        user_id = %user_id,
        node_id = %node_id,
        old_weight = ?old_weight,
        new_weight = req.weight,
        changed = old_weight != Some(req.weight),
        at = %Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    );

    Ok(Json(AdminUserNodeWeightItem {
        node_id,
        weight: req.weight,
    }))
}

#[derive(Debug, Deserialize)]
struct ScopeQuery {
    scope: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaResetPolicy {
    Monthly,
    Unlimited,
}

fn resolve_node_quota_reset_for_status(
    store: &JsonSnapshotStore,
    node_id: &str,
) -> Result<(QuotaResetPolicy, CycleTimeZone, u8), ApiError> {
    let node = store
        .get_node(node_id)
        .ok_or_else(|| ApiError::not_found(format!("node not found: {node_id}")))?;

    let (policy, day_of_month, tz) = match node.quota_reset {
        NodeQuotaReset::Unlimited { tz_offset_minutes } => (
            QuotaResetPolicy::Unlimited,
            1,
            match tz_offset_minutes {
                Some(tz_offset_minutes) => CycleTimeZone::FixedOffsetMinutes { tz_offset_minutes },
                None => CycleTimeZone::Local,
            },
        ),
        NodeQuotaReset::Monthly {
            day_of_month,
            tz_offset_minutes,
        } => (
            QuotaResetPolicy::Monthly,
            day_of_month,
            match tz_offset_minutes {
                Some(tz_offset_minutes) => CycleTimeZone::FixedOffsetMinutes { tz_offset_minutes },
                None => CycleTimeZone::Local,
            },
        ),
    };

    if !(1..=31).contains(&day_of_month) {
        return Err(ApiError::internal(format!(
            "invalid day_of_month: {day_of_month}"
        )));
    }

    Ok((policy, tz, day_of_month))
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AdminUserQuotaLimitKind {
    /// A true "unlimited" quota (no budget) for the relevant scope.
    Unlimited,
    /// A static, per-user quota limit (legacy mode).
    Fixed,
    /// Shared node quota: this is the user's derived base share of the node budget.
    SharedBase,
    /// Shared node quota: no base share; user can only consume overflow.
    SharedOpportunistic,
    /// Aggregated across nodes where quota kinds differ (non-unlimited).
    Mixed,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminUserQuotaSummaryItem {
    user_id: String,
    quota_limit_kind: AdminUserQuotaLimitKind,
    quota_limit_bytes: u64,
    used_bytes: u64,
    remaining_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct AdminUserQuotaSummariesResponse {
    partial: bool,
    unreachable_nodes: Vec<String>,
    items: Vec<AdminUserQuotaSummaryItem>,
}

#[derive(Debug, Deserialize)]
struct AdminUserQuotaSummaryItemWire {
    user_id: String,
    #[serde(default)]
    quota_limit_kind: Option<AdminUserQuotaLimitKind>,
    quota_limit_bytes: u64,
    used_bytes: u64,
    remaining_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct AdminUserQuotaSummariesResponseWire {
    items: Vec<AdminUserQuotaSummaryItemWire>,
}

fn normalize_quota_limit_kind(
    quota_limit_bytes: u64,
    kind: Option<AdminUserQuotaLimitKind>,
) -> AdminUserQuotaLimitKind {
    // Backward-compat: older nodes didn't return `quota_limit_kind`; they used
    // `quota_limit_bytes == 0` to mean "unlimited".
    kind.unwrap_or({
        if quota_limit_bytes == 0 {
            AdminUserQuotaLimitKind::Unlimited
        } else {
            AdminUserQuotaLimitKind::Fixed
        }
    })
}

fn merge_quota_limit_kind(
    a: &AdminUserQuotaLimitKind,
    b: &AdminUserQuotaLimitKind,
) -> AdminUserQuotaLimitKind {
    use AdminUserQuotaLimitKind as K;
    match (a, b) {
        (K::Unlimited, _) | (_, K::Unlimited) => K::Unlimited,
        (x, y) if x == y => x.clone(),
        _ => K::Mixed,
    }
}

fn build_local_user_quota_summaries(
    store: &JsonSnapshotStore,
    local_node_id: &str,
) -> Result<Vec<AdminUserQuotaSummaryItem>, ApiError> {
    let now = Utc::now();

    let local_node_quota_limit_bytes = store
        .get_node(local_node_id)
        .map(|n| n.quota_limit_bytes)
        .unwrap_or(0);
    let shared_quota_enabled = local_node_quota_limit_bytes > 0;

    let endpoints_by_id = store
        .list_endpoints()
        .into_iter()
        .map(|e| (e.endpoint_id.clone(), e))
        .collect::<std::collections::BTreeMap<_, _>>();

    // Group memberships by user_id for this node to match quota enforcement behavior.
    let mut memberships_by_user: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for membership in store.state().node_user_endpoint_memberships.iter() {
        let endpoint = match endpoints_by_id.get(&membership.endpoint_id) {
            Some(endpoint) => endpoint,
            None => continue,
        };
        if endpoint.node_id != local_node_id {
            continue;
        }
        memberships_by_user
            .entry(membership.user_id.clone())
            .or_default()
            .push(crate::state::membership_key(
                &membership.user_id,
                &membership.endpoint_id,
            ));
    }

    // In shared-quota mode, the per-user "limit" is derived from the node budget and the user's
    // tier/weight. Compute it once so the loop can stay simple and stable.
    let mut shared_cycle: Option<(QuotaResetPolicy, CycleTimeZone, u8)> = None;
    let mut shared_base_by_user: std::collections::BTreeMap<String, u64> =
        std::collections::BTreeMap::new();
    if shared_quota_enabled {
        let (policy, tz, day_of_month) = resolve_node_quota_reset_for_status(store, local_node_id)?;
        shared_cycle = Some((policy, tz, day_of_month));

        if policy != QuotaResetPolicy::Unlimited {
            // Only allocate base quota among P1/P2 users (matching enforcement behavior).
            let mut items: Vec<(String, u16)> = Vec::new();
            for user_id in memberships_by_user.keys() {
                if user_id == crate::endpoint_probe::PROBE_USER_ID {
                    continue;
                }
                let tier = store
                    .get_user(user_id)
                    .map(|u| u.priority_tier)
                    .unwrap_or_default();
                if tier == crate::domain::UserPriorityTier::P3 {
                    continue;
                }
                let weight = store.resolve_user_node_weight(user_id, local_node_id);
                items.push((user_id.clone(), weight));
            }
            items.sort_by(|a, b| a.0.cmp(&b.0));
            items.dedup_by(|a, b| a.0 == b.0);

            let distributable =
                crate::quota_policy::distributable_bytes(local_node_quota_limit_bytes);
            for (user_id, base) in
                crate::quota_policy::allocate_total_by_weight(distributable, &items)
            {
                shared_base_by_user.insert(user_id, base);
            }
        }
    }

    let mut items = Vec::new();
    for user in store.list_users() {
        let user_id = user.user_id;
        let membership_keys = memberships_by_user.remove(&user_id).unwrap_or_default();

        // Under the shared node quota policy, per-user quota summaries are derived from the
        // node's quota budget + quota_reset (not from per-grant/static quotas).
        let (quota_limit_kind, quota_limit_bytes, policy, tz, day_of_month) =
            if shared_quota_enabled {
                if membership_keys.is_empty() {
                    continue;
                }
                let (policy, tz, day_of_month) = shared_cycle
                    .as_ref()
                    .cloned()
                    .expect("shared_cycle is set when shared_quota_enabled");

                if policy == QuotaResetPolicy::Unlimited {
                    (
                        AdminUserQuotaLimitKind::Unlimited,
                        0,
                        policy,
                        tz,
                        day_of_month,
                    )
                } else {
                    let tier = store
                        .get_user(&user_id)
                        .map(|u| u.priority_tier)
                        .unwrap_or_default();
                    if tier == crate::domain::UserPriorityTier::P3 {
                        // P3 has no fixed base share; it can only consume overflow.
                        (
                            AdminUserQuotaLimitKind::SharedOpportunistic,
                            0,
                            policy,
                            tz,
                            day_of_month,
                        )
                    } else {
                        let base = shared_base_by_user.get(&user_id).copied().unwrap_or(0);
                        (
                            AdminUserQuotaLimitKind::SharedBase,
                            base,
                            policy,
                            tz,
                            day_of_month,
                        )
                    }
                }
            } else {
                // No fixed quota in membership-only mode. Still include users that have access
                // so the admin UI can show current usage under an unlimited budget.
                if membership_keys.is_empty() {
                    continue;
                };
                (
                    AdminUserQuotaLimitKind::Unlimited,
                    0,
                    QuotaResetPolicy::Unlimited,
                    CycleTimeZone::Local,
                    1,
                )
            };

        let (cycle_start_at, cycle_end_at) = if policy == QuotaResetPolicy::Monthly {
            let (cycle_start, cycle_end) = current_cycle_window_at(tz, day_of_month, now)
                .map_err(|e| ApiError::internal(e.to_string()))?;
            (Some(cycle_start.to_rfc3339()), Some(cycle_end.to_rfc3339()))
        } else {
            (None, None)
        };

        let used_bytes = membership_keys.into_iter().fold(0u64, |acc, key| {
            let usage = store.get_membership_usage(&key);
            let Some(usage) = usage else {
                return acc;
            };
            if let (Some(expected_start), Some(expected_end)) = (&cycle_start_at, &cycle_end_at)
                && (usage.cycle_start_at != *expected_start || usage.cycle_end_at != *expected_end)
            {
                return acc;
            }
            acc.saturating_add(usage.used_bytes)
        });

        let remaining_bytes = match quota_limit_kind {
            AdminUserQuotaLimitKind::Unlimited | AdminUserQuotaLimitKind::SharedOpportunistic => 0,
            _ => quota_limit_bytes.saturating_sub(used_bytes),
        };
        items.push(AdminUserQuotaSummaryItem {
            user_id,
            quota_limit_kind,
            quota_limit_bytes,
            used_bytes,
            remaining_bytes,
        });
    }

    Ok(items)
}

async fn admin_list_user_quota_summaries(
    Extension(state): Extension<AppState>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<AdminUserQuotaSummariesResponse>, ApiError> {
    if let Some(scope) = query.scope.as_deref()
        && scope != "local"
    {
        return Err(ApiError::invalid_request(
            "invalid scope, expected local or omit",
        ));
    }

    let local_node_id = state.cluster.node_id.clone();
    let local_items = {
        let store = state.store.lock().await;
        build_local_user_quota_summaries(&store, &local_node_id)?
    };

    if query.scope.as_deref() == Some("local") {
        return Ok(Json(AdminUserQuotaSummariesResponse {
            partial: false,
            unreachable_nodes: Vec::new(),
            items: local_items,
        }));
    }

    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let client = state.mesh_client.clone();

    let mut unreachable_nodes = Vec::new();

    let mut totals: std::collections::BTreeMap<String, AdminUserQuotaSummaryItem> =
        std::collections::BTreeMap::new();

    for item in local_items {
        totals.insert(item.user_id.clone(), item);
    }

    for node in nodes {
        if node.node_id == local_node_id {
            continue;
        }
        let base = node.api_base_url.trim_end_matches('/');
        if base.is_empty() {
            unreachable_nodes.push(node.node_id);
            continue;
        }
        let response = match send_mesh_internal_read(
            &state,
            &client,
            &node,
            "/api/admin/_internal/users/quota-summaries".to_string(),
            mesh::PEER_READ_FIRST_BYTE_BUDGET,
        )
        .await
        {
            Ok(response) => response,
            _ => {
                unreachable_nodes.push(node.node_id);
                continue;
            }
        };

        if !response.status().is_success() {
            unreachable_nodes.push(node.node_id);
            continue;
        }

        match response.json::<AdminUserQuotaSummariesResponseWire>().await {
            Ok(remote) => {
                for wire in remote.items {
                    let item = AdminUserQuotaSummaryItem {
                        user_id: wire.user_id,
                        quota_limit_kind: normalize_quota_limit_kind(
                            wire.quota_limit_bytes,
                            wire.quota_limit_kind,
                        ),
                        quota_limit_bytes: wire.quota_limit_bytes,
                        used_bytes: wire.used_bytes,
                        remaining_bytes: wire.remaining_bytes,
                    };
                    totals
                        .entry(item.user_id.clone())
                        .and_modify(|entry| {
                            // Keep semantics consistent with enforcement: any truly unlimited node
                            // makes the aggregated quota unlimited.
                            entry.used_bytes = entry.used_bytes.saturating_add(item.used_bytes);
                            entry.quota_limit_kind = merge_quota_limit_kind(
                                &entry.quota_limit_kind,
                                &item.quota_limit_kind,
                            );

                            if matches!(entry.quota_limit_kind, AdminUserQuotaLimitKind::Unlimited)
                            {
                                entry.quota_limit_bytes = 0;
                                entry.remaining_bytes = 0;
                            } else {
                                entry.quota_limit_bytes = entry
                                    .quota_limit_bytes
                                    .saturating_add(item.quota_limit_bytes);
                                entry.remaining_bytes =
                                    entry.remaining_bytes.saturating_add(item.remaining_bytes);
                            }
                        })
                        .or_insert(item);
                }
            }
            Err(_) => unreachable_nodes.push(node.node_id),
        }
    }

    let partial = !unreachable_nodes.is_empty();
    Ok(Json(AdminUserQuotaSummariesResponse {
        partial,
        unreachable_nodes,
        items: totals.into_values().collect(),
    }))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AdminUserNodeQuotaStatusItem {
    user_id: String,
    node_id: String,
    quota_limit_bytes: u64,
    used_bytes: u64,
    remaining_bytes: u64,
    cycle_end_at: Option<String>,
    quota_reset_source: QuotaResetSource,
}

#[derive(Debug, Serialize, Deserialize)]
struct AdminUserNodeQuotaStatusResponse {
    partial: bool,
    unreachable_nodes: Vec<String>,
    items: Vec<AdminUserNodeQuotaStatusItem>,
}

fn build_local_user_node_quota_status(
    store: &JsonSnapshotStore,
    local_node_id: &str,
    user_id: &str,
) -> Result<Vec<AdminUserNodeQuotaStatusItem>, ApiError> {
    let now = Utc::now();
    let node_quota_limit_bytes = store
        .get_node(local_node_id)
        .map(|n| n.quota_limit_bytes)
        .unwrap_or(0);
    let (policy, tz, day_of_month) = resolve_node_quota_reset_for_status(store, local_node_id)?;
    let (cycle_start_at, cycle_end_at) = if policy == QuotaResetPolicy::Monthly {
        let (cycle_start, cycle_end) = current_cycle_window_at(tz, day_of_month, now)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        (Some(cycle_start.to_rfc3339()), Some(cycle_end.to_rfc3339()))
    } else {
        (None, None)
    };

    let endpoints_by_id = store
        .list_endpoints()
        .into_iter()
        .map(|e| (e.endpoint_id.clone(), e))
        .collect::<std::collections::BTreeMap<_, _>>();

    let membership_keys: Vec<String> = store
        .state()
        .node_user_endpoint_memberships
        .iter()
        .filter(|m| m.user_id == user_id)
        .filter(|m| {
            endpoints_by_id
                .get(&m.endpoint_id)
                .is_some_and(|ep| ep.node_id == local_node_id)
        })
        .map(|m| crate::state::membership_key(&m.user_id, &m.endpoint_id))
        .collect();

    if membership_keys.is_empty() {
        return Ok(Vec::new());
    }

    let tier = store
        .get_user(user_id)
        .map(|u| u.priority_tier)
        .unwrap_or_default();

    let quota_limit_bytes =
        if node_quota_limit_bytes == 0 || tier == crate::domain::UserPriorityTier::P3 {
            0
        } else {
            // Compute the user's base share of the node budget (P1/P2 only).
            let mut items: Vec<(String, u16)> = Vec::new();
            let mut node_user_ids = BTreeSet::<String>::new();
            for m in store.state().node_user_endpoint_memberships.iter() {
                if endpoints_by_id
                    .get(&m.endpoint_id)
                    .is_some_and(|ep| ep.node_id == local_node_id)
                {
                    node_user_ids.insert(m.user_id.clone());
                }
            }

            for uid in node_user_ids {
                if uid == crate::endpoint_probe::PROBE_USER_ID {
                    continue;
                }
                let tier = store
                    .get_user(&uid)
                    .map(|u| u.priority_tier)
                    .unwrap_or_default();
                if tier == crate::domain::UserPriorityTier::P3 {
                    continue;
                }
                let weight = store.resolve_user_node_weight(&uid, local_node_id);
                items.push((uid, weight));
            }
            items.sort_by(|a, b| a.0.cmp(&b.0));
            items.dedup_by(|a, b| a.0 == b.0);

            let distributable = crate::quota_policy::distributable_bytes(node_quota_limit_bytes);
            let base_by_user = crate::quota_policy::allocate_total_by_weight(distributable, &items);
            base_by_user
                .into_iter()
                .find_map(|(uid, base)| (uid == user_id).then_some(base))
                .unwrap_or(0)
        };

    let used_bytes = membership_keys.iter().fold(0u64, |acc, key| {
        let Some(usage) = store.get_membership_usage(key) else {
            return acc;
        };
        if let (Some(expected_start), Some(expected_end)) = (&cycle_start_at, &cycle_end_at)
            && (usage.cycle_start_at != *expected_start || usage.cycle_end_at != *expected_end)
        {
            return acc;
        }
        acc.saturating_add(usage.used_bytes)
    });

    let remaining_bytes = match quota_limit_bytes {
        0 => 0,
        _ => quota_limit_bytes.saturating_sub(used_bytes),
    };
    Ok(vec![AdminUserNodeQuotaStatusItem {
        user_id: user_id.to_string(),
        node_id: local_node_id.to_string(),
        quota_limit_bytes,
        used_bytes,
        remaining_bytes,
        cycle_end_at,
        quota_reset_source: QuotaResetSource::Node,
    }])
}

async fn admin_get_user_node_quota_status(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> Result<Json<AdminUserNodeQuotaStatusResponse>, ApiError> {
    if let Some(scope) = query.scope.as_deref()
        && scope != "local"
    {
        return Err(ApiError::invalid_request(
            "invalid scope, expected local or omit",
        ));
    }

    let local_node_id = state.cluster.node_id.clone();
    let local_items = {
        let store = state.store.lock().await;
        if store.get_user(&user_id).is_none() {
            return Err(ApiError::not_found(format!("user not found: {user_id}")));
        }
        build_local_user_node_quota_status(&store, &local_node_id, &user_id)?
    };

    if query.scope.as_deref() == Some("local") {
        return Ok(Json(AdminUserNodeQuotaStatusResponse {
            partial: false,
            unreachable_nodes: Vec::new(),
            items: local_items,
        }));
    }

    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let client = state.mesh_client.clone();

    let mut items = local_items;
    let mut unreachable_nodes = Vec::new();

    for node in nodes {
        if node.node_id == local_node_id {
            continue;
        }
        let base = node.api_base_url.trim_end_matches('/');
        if base.is_empty() {
            unreachable_nodes.push(node.node_id);
            continue;
        }
        let response = match send_mesh_internal_read(
            &state,
            &client,
            &node,
            format!("/api/admin/_internal/users/{user_id}/node-quotas/status"),
            mesh::PEER_READ_FIRST_BYTE_BUDGET,
        )
        .await
        {
            Ok(response) => response,
            _ => {
                unreachable_nodes.push(node.node_id);
                continue;
            }
        };

        if !response.status().is_success() {
            unreachable_nodes.push(node.node_id);
            continue;
        }

        match response.json::<AdminUserNodeQuotaStatusResponse>().await {
            Ok(remote) => items.extend(remote.items),
            Err(_) => unreachable_nodes.push(node.node_id),
        }
    }

    let partial = !unreachable_nodes.is_empty();
    Ok(Json(AdminUserNodeQuotaStatusResponse {
        partial,
        unreachable_nodes,
        items,
    }))
}

async fn admin_internal_list_user_quota_summaries(
    Extension(state): Extension<AppState>,
) -> Result<Json<AdminUserQuotaSummariesResponse>, ApiError> {
    let local_node_id = state.cluster.node_id.clone();
    let items = {
        let store = state.store.lock().await;
        build_local_user_quota_summaries(&store, &local_node_id)?
    };
    Ok(Json(AdminUserQuotaSummariesResponse {
        partial: false,
        unreachable_nodes: Vec::new(),
        items,
    }))
}

async fn admin_internal_get_user_node_quota_status(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<AdminUserNodeQuotaStatusResponse>, ApiError> {
    let local_node_id = state.cluster.node_id.clone();
    let items = {
        let store = state.store.lock().await;
        if store.get_user(&user_id).is_none() {
            return Err(ApiError::not_found(format!("user not found: {user_id}")));
        }
        build_local_user_node_quota_status(&store, &local_node_id, &user_id)?
    };
    Ok(Json(AdminUserNodeQuotaStatusResponse {
        partial: false,
        unreachable_nodes: Vec::new(),
        items,
    }))
}

async fn admin_put_user_node_quota(
    Extension(state): Extension<AppState>,
    Path((user_id, node_id)): Path<(String, String)>,
    ApiJson(req): ApiJson<serde_json::Value>,
) -> Result<Json<UserNodeQuota>, ApiError> {
    // Deprecated: static per-user node quotas can bypass the shared quota policy.
    // Keep the read-only status endpoints; deny writes.
    let _ = (&state, &user_id, &node_id, &req);
    Err(ApiError::new(
        "gone",
        StatusCode::GONE,
        "user node quotas are no longer editable; configure node quota_limit_bytes + user node weights instead",
    ))
}

async fn admin_get_user_access(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<GetUserAccessResponse>, ApiError> {
    let store = state.store.lock().await;
    let items = store.list_user_access(&user_id).map_err(ApiError::from)?;
    let auto_assign_endpoint_kinds = store
        .list_user_auto_assign_endpoint_kinds(&user_id)
        .map_err(ApiError::from)?;
    Ok(Json(GetUserAccessResponse {
        items,
        auto_assign_endpoint_kinds,
    }))
}

async fn admin_put_user_access(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    ApiJson(req): ApiJson<PutUserAccessRequest>,
) -> Result<Json<PutUserAccessResponse>, ApiError> {
    // Dedup by endpoint_id (hard-cut semantics).
    let endpoint_ids = req
        .items
        .into_iter()
        .map(|i| i.endpoint_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    let out = raft_write(
        &state,
        DesiredStateCommand::ReplaceUserAccess {
            user_id: user_id.clone(),
            endpoint_ids,
        },
    )
    .await?;
    let crate::state::DesiredStateApplyResult::UserAccessReplaced { created, deleted } = out else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };

    let items = {
        let store = state.store.lock().await;
        store.list_user_access(&user_id).map_err(ApiError::from)?
    };
    let auto_assign_endpoint_kinds = {
        let store = state.store.lock().await;
        store
            .list_user_auto_assign_endpoint_kinds(&user_id)
            .map_err(ApiError::from)?
    };

    // Access changes should take effect immediately on the data plane.
    state.reconcile.request_full();

    Ok(Json(PutUserAccessResponse {
        created,
        deleted,
        items,
        auto_assign_endpoint_kinds,
    }))
}

fn ensure_yaml_sequence_or_empty(raw: &str, field_name: &str) -> Result<(), ApiError> {
    if raw.trim().is_empty() {
        return Ok(());
    }
    let value: serde_yaml::Value = serde_yaml::from_str(raw)
        .map_err(|e| ApiError::invalid_request(format!("{field_name} must be valid yaml: {e}")))?;
    if !matches!(value, serde_yaml::Value::Sequence(_)) {
        return Err(ApiError::invalid_request(format!(
            "{field_name} must be a yaml sequence or empty string"
        )));
    }
    Ok(())
}

fn ensure_yaml_mapping_or_empty(raw: &str, field_name: &str) -> Result<(), ApiError> {
    if raw.trim().is_empty() {
        return Ok(());
    }
    let value: serde_yaml::Value = serde_yaml::from_str(raw)
        .map_err(|e| ApiError::invalid_request(format!("{field_name} must be valid yaml: {e}")))?;
    if !matches!(value, serde_yaml::Value::Mapping(_)) {
        return Err(ApiError::invalid_request(format!(
            "{field_name} must be a yaml mapping or empty string"
        )));
    }
    Ok(())
}

fn validate_user_mihomo_profile_payload(
    req: PutUserMihomoProfileRequest,
) -> Result<crate::state::UserMihomoProfile, ApiError> {
    if req.mixin_yaml.trim().is_empty() {
        return Err(ApiError::invalid_request("mixin_yaml is required"));
    }

    let mixin_root: serde_yaml::Value = serde_yaml::from_str(&req.mixin_yaml)
        .map_err(|e| ApiError::invalid_request(format!("mixin_yaml must be valid yaml: {e}")))?;
    let serde_yaml::Value::Mapping(mixin_map) = mixin_root else {
        return Err(ApiError::invalid_request(
            "mixin_yaml must be a yaml mapping",
        ));
    };
    if mixin_map.contains_key(serde_yaml::Value::String("proxies".to_string()))
        && !req.extra_proxies_yaml.trim().is_empty()
    {
        return Err(ApiError::invalid_request(
            "mixin_yaml.proxies cannot be combined with extra_proxies_yaml",
        ));
    }
    if mixin_map.contains_key(serde_yaml::Value::String("proxy-providers".to_string()))
        && !req.extra_proxy_providers_yaml.trim().is_empty()
    {
        return Err(ApiError::invalid_request(
            "mixin_yaml.proxy-providers cannot be combined with extra_proxy_providers_yaml",
        ));
    }

    ensure_yaml_sequence_or_empty(&req.extra_proxies_yaml, "extra_proxies_yaml")?;
    ensure_yaml_mapping_or_empty(
        &req.extra_proxy_providers_yaml,
        "extra_proxy_providers_yaml",
    )?;

    Ok(crate::state::UserMihomoProfile {
        mixin_yaml: req.mixin_yaml,
        extra_proxies_yaml: req.extra_proxies_yaml,
        extra_proxy_providers_yaml: req.extra_proxy_providers_yaml,
    })
}

async fn admin_get_user_mihomo_profile(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<AdminUserMihomoProfileResponse>, ApiError> {
    let store = state.store.lock().await;
    if store.get_user(&user_id).is_none() {
        return Err(ApiError::not_found(format!("user not found: {user_id}")));
    }
    let profile = store.get_user_mihomo_profile(&user_id).unwrap_or_default();
    Ok(Json(profile.into()))
}

async fn admin_put_user_mihomo_profile(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
    ApiJson(req): ApiJson<PutUserMihomoProfileRequest>,
) -> Result<Json<AdminUserMihomoProfileResponse>, ApiError> {
    let profile = validate_user_mihomo_profile_payload(req)?;
    validate_user_mihomo_profile_final_render(&state, &user_id, &profile).await?;
    let _ = raft_write(
        &state,
        DesiredStateCommand::SetUserMihomoProfile {
            user_id: user_id.clone(),
            profile: profile.clone(),
        },
    )
    .await?;

    Ok(Json(profile.into()))
}

async fn validate_user_mihomo_profile_final_render(
    state: &AppState,
    user_id: &str,
    profile: &crate::state::UserMihomoProfile,
) -> Result<(), ApiError> {
    let Some(ca_key_pem) = state.cluster_ca_key_pem.as_ref().as_deref() else {
        return Err(ApiError::internal("cluster ca key is unavailable"));
    };

    let (user, memberships, endpoints, nodes, node_egress_probes) = {
        let store = state.store.lock().await;
        let user = store
            .get_user(user_id)
            .ok_or_else(|| ApiError::not_found(format!("user not found: {user_id}")))?;
        let memberships = store
            .list_user_access(&user.user_id)
            .map_err(ApiError::from)?;
        let endpoints = store.list_endpoints();
        let nodes = store.list_nodes();
        let node_egress_probes = store.list_node_egress_probes();
        (user, memberships, endpoints, nodes, node_egress_probes)
    };

    let system_provider_url = format!(
        "https://127.0.0.1:62416/api/sub/{}/mihomo/provider/system",
        user.subscription_token
    );
    crate::subscription::validate_mihomo_profile_via_provider_render(
        ca_key_pem,
        &user,
        &memberships,
        &endpoints,
        &nodes,
        &node_egress_probes,
        profile,
        &system_provider_url,
    )
    .map_err(|err| ApiError::invalid_request(err.to_string()))
}

async fn admin_reset_user_credentials(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<ResetUserCredentialsResponse>, ApiError> {
    let out = raft_write(
        &state,
        DesiredStateCommand::BumpUserCredentialEpoch {
            user_id: user_id.clone(),
        },
    )
    .await?;
    let crate::state::DesiredStateApplyResult::UserCredentialEpochBumped {
        user_id,
        credential_epoch,
    } = out
    else {
        return Err(ApiError::internal("unexpected raft apply result"));
    };

    // Credential rotation should take effect immediately on the data plane.
    state.reconcile.request_full();

    Ok(Json(ResetUserCredentialsResponse {
        user_id,
        credential_epoch,
    }))
}

#[derive(Debug, Deserialize)]
struct AlertsQuery {
    scope: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AlertItem {
    #[serde(rename = "type")]
    alert_type: String,
    membership_key: String,
    user_id: String,
    endpoint_id: String,
    owner_node_id: String,
    quota_banned: bool,
    quota_banned_at: Option<String>,
    message: String,
    action_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metric: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    opened_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_bucket_start_unix_seconds: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct AlertsResponse {
    partial: bool,
    unreachable_nodes: Vec<String>,
    items: Vec<AlertItem>,
}

const ALERT_TYPE_QUOTA_BANNED: &str = "quota_banned_membership";
const ALERT_MESSAGE_QUOTA_BANNED: &str = "quota enforced on owner node (membership is blocked)";
const ALERT_ACTION_HINT_QUOTA_BANNED: &str = "wait for rollover/unban or adjust quota policy";

fn build_local_alerts(store: &JsonSnapshotStore, local_node_id: &str) -> Vec<AlertItem> {
    let mut items = Vec::new();
    let endpoints_by_id = store
        .list_endpoints()
        .into_iter()
        .map(|e| (e.endpoint_id.clone(), e))
        .collect::<std::collections::BTreeMap<_, _>>();

    for membership in store.state().node_user_endpoint_memberships.iter() {
        let endpoint = match endpoints_by_id.get(&membership.endpoint_id) {
            Some(endpoint) => endpoint,
            None => continue,
        };
        if endpoint.node_id != local_node_id {
            continue;
        }

        let membership_key =
            crate::state::membership_key(&membership.user_id, &membership.endpoint_id);
        let usage = match store.get_membership_usage(&membership_key) {
            Some(usage) => usage,
            None => continue,
        };
        if !usage.quota_banned {
            continue;
        }

        items.push(AlertItem {
            alert_type: ALERT_TYPE_QUOTA_BANNED.to_string(),
            membership_key,
            user_id: membership.user_id.clone(),
            endpoint_id: endpoint.endpoint_id.clone(),
            owner_node_id: endpoint.node_id.clone(),
            quota_banned: usage.quota_banned,
            quota_banned_at: usage.quota_banned_at.clone(),
            message: ALERT_MESSAGE_QUOTA_BANNED.to_string(),
            action_hint: ALERT_ACTION_HINT_QUOTA_BANNED.to_string(),
            node_id: None,
            resource_node_id: None,
            scope: None,
            metric: None,
            severity: None,
            opened_at: None,
            latest_bucket_start_unix_seconds: None,
        });
    }
    items
}

async fn admin_get_alerts(
    Extension(state): Extension<AppState>,
    Query(query): Query<AlertsQuery>,
) -> Result<Json<AlertsResponse>, ApiError> {
    Ok(Json(
        admin_get_alerts_response(&state, query.scope.as_deref()).await?,
    ))
}

async fn admin_internal_get_alerts(
    Extension(state): Extension<AppState>,
) -> Result<Json<AlertsResponse>, ApiError> {
    Ok(Json(
        admin_get_alerts_response(&state, Some("local")).await?,
    ))
}

async fn fallback_not_found() -> ApiError {
    ApiError::not_found("not found")
}

#[derive(Debug, Deserialize)]
struct SubscriptionQuery {
    format: Option<String>,
    external_resources: Option<String>,
}

#[derive(Clone)]
struct SubscriptionContext {
    user: User,
    memberships: Vec<crate::state::NodeUserEndpointMembership>,
    endpoints: Vec<Endpoint>,
    nodes: Vec<Node>,
    node_egress_probes: BTreeMap<String, NodeEgressProbeState>,
    mihomo_profile: Option<crate::state::UserMihomoProfile>,
}

#[derive(Clone, Copy)]
enum MihomoRenderMode {
    Provider,
    ProviderSystem,
}

fn text_plain_utf8(body: String) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "text/plain; charset=utf-8".parse().unwrap(),
    );
    (headers, body).into_response()
}

fn text_yaml_utf8(body: String) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "text/yaml; charset=utf-8".parse().unwrap(),
    );
    (headers, body).into_response()
}

async fn load_subscription_context(
    state: &AppState,
    subscription_token: &str,
) -> Result<SubscriptionContext, ApiError> {
    let store = state.store.lock().await;
    let user = store
        .get_user_by_subscription_token(subscription_token)
        .ok_or_else(|| ApiError::not_found("not found"))?;
    let memberships = store
        .list_user_access(&user.user_id)
        .map_err(ApiError::from)?;
    let endpoints = store.list_endpoints();
    let nodes = store.list_nodes();
    let node_egress_probes = store.list_node_egress_probes();
    let mihomo_profile = store.get_user_mihomo_profile(&user.user_id);
    Ok(SubscriptionContext {
        user,
        memberships,
        endpoints,
        nodes,
        node_egress_probes,
        mihomo_profile,
    })
}

fn map_subscription_render_error(err: subscription::SubscriptionError) -> ApiError {
    match err {
        other @ subscription::SubscriptionError::MihomoReservedProxyProviderNameConflict {
            ..
        }
        | other @ subscription::SubscriptionError::MihomoReservedProxyNameConflict { .. }
        | other @ subscription::SubscriptionError::MihomoExtraProxyConflict { .. }
        | other @ subscription::SubscriptionError::MihomoExtraProxyProviderConflict { .. }
        | other @ subscription::SubscriptionError::MihomoInvalidFinalConfigReference { .. } => {
            ApiError::invalid_request(other.to_string())
        }
        other @ subscription::SubscriptionError::MihomoExternalResourceMirrorInvalid { .. } => {
            ApiError::unprocessable_entity(other.to_string())
        }
        other => ApiError::internal(format!("failed to build subscription: {other}")),
    }
}

fn first_header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn forwarded_pair(value: &str, key: &str) -> Option<String> {
    value.split(',').next()?.split(';').find_map(|segment| {
        let (raw_key, raw_value) = segment.trim().split_once('=')?;
        raw_key
            .trim()
            .eq_ignore_ascii_case(key)
            .then(|| raw_value.trim().trim_matches('"').to_string())
    })
}

fn normalized_origin_from_url(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    let host = url.host_str()?;
    let mut origin = format!("{}://{host}", url.scheme());
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(origin)
}

fn resolve_request_origin(headers: &HeaderMap, fallback_api_base_url: &str) -> String {
    let fallback_origin = normalized_origin_from_url(fallback_api_base_url)
        .unwrap_or_else(|| fallback_api_base_url.trim_end_matches('/').to_string());
    let fallback_scheme = fallback_origin
        .split("://")
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("https");

    if let Some(forwarded) = first_header_value(headers, "forwarded")
        && let Some(host) = forwarded_pair(&forwarded, "host")
    {
        let scheme =
            forwarded_pair(&forwarded, "proto").unwrap_or_else(|| fallback_scheme.to_string());
        return format!("{scheme}://{host}");
    }

    let scheme = first_header_value(headers, "x-forwarded-proto")
        .unwrap_or_else(|| fallback_scheme.to_string());
    let forwarded_port = first_header_value(headers, "x-forwarded-port");
    if let Some(mut host) = first_header_value(headers, "x-forwarded-host")
        .or_else(|| first_header_value(headers, "host"))
    {
        if let Some(port) = forwarded_port
            && !host.contains(':')
        {
            host.push(':');
            host.push_str(&port);
        }
        return format!("{scheme}://{host}");
    }

    fallback_origin
}

fn render_mihomo_subscription(
    ca_key_pem: &str,
    ctx: &SubscriptionContext,
    mode: MihomoRenderMode,
    headers: &HeaderMap,
    fallback_api_base_url: &str,
    external_resource_mode: subscription::MihomoExternalResourceMode,
) -> Result<Response, ApiError> {
    match mode {
        MihomoRenderMode::ProviderSystem => subscription::build_mihomo_provider_system_yaml(
            ca_key_pem,
            &ctx.user,
            &ctx.memberships,
            &ctx.endpoints,
            &ctx.nodes,
        )
        .map(text_yaml_utf8)
        .map_err(map_subscription_render_error),
        MihomoRenderMode::Provider => {
            if let Some(profile) = &ctx.mihomo_profile {
                let origin = resolve_request_origin(headers, fallback_api_base_url);
                let system_provider_url = format!(
                    "{origin}/api/sub/{}/mihomo/provider/system",
                    ctx.user.subscription_token
                );
                let resource_mirror_base_url = format!("{origin}/api/mihomo/resources");
                subscription::build_mihomo_provider_yaml_with_node_probes_mode(
                    ca_key_pem,
                    &ctx.user,
                    &ctx.memberships,
                    &ctx.endpoints,
                    &ctx.nodes,
                    &ctx.node_egress_probes,
                    profile,
                    &system_provider_url,
                    external_resource_mode,
                    &resource_mirror_base_url,
                )
                .map(text_yaml_utf8)
                .map_err(map_subscription_render_error)
            } else {
                if external_resource_mode == subscription::MihomoExternalResourceMode::Mirror {
                    return Err(ApiError::unprocessable_entity(
                        "external resource mirror requires a Mihomo profile",
                    ));
                }
                subscription::build_clash_yaml(
                    ca_key_pem,
                    &ctx.user,
                    &ctx.memberships,
                    &ctx.endpoints,
                    &ctx.nodes,
                )
                .map(text_yaml_utf8)
                .map_err(map_subscription_render_error)
            }
        }
    }
}

async fn get_subscription(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
    Path(subscription_token): Path<String>,
    axum::extract::Query(query): axum::extract::Query<SubscriptionQuery>,
) -> Result<Response, ApiError> {
    let format = match query.format.as_deref() {
        None => "base64",
        Some("raw") => "raw",
        Some("clash") => "clash",
        Some("mihomo") => "mihomo",
        Some(_) => {
            return Err(ApiError::invalid_request(
                "invalid format, expected raw|clash|mihomo or omit for base64",
            ));
        }
    };

    let external_resource_mode = match query.external_resources.as_deref() {
        None => subscription::MihomoExternalResourceMode::Direct,
        Some("mirror") if format == "mihomo" => subscription::MihomoExternalResourceMode::Mirror,
        Some("mirror") => {
            return Err(ApiError::invalid_request(
                "external_resources=mirror is only supported for mihomo",
            ));
        }
        Some(_) => {
            return Err(ApiError::invalid_request(
                "invalid external_resources, expected mirror or omit",
            ));
        }
    };

    let ca_key_pem = state
        .cluster_ca_key_pem
        .as_ref()
        .as_ref()
        .ok_or_else(|| ApiError::internal("cluster ca key is not available on this node"))?;

    let ctx = load_subscription_context(&state, &subscription_token).await?;

    match format {
        "raw" => subscription::build_raw_text(
            ca_key_pem,
            &ctx.user,
            &ctx.memberships,
            &ctx.endpoints,
            &ctx.nodes,
        )
        .map(text_plain_utf8)
        .map_err(|_e| ApiError::internal("failed to build subscription")),
        "base64" => subscription::build_base64(
            ca_key_pem,
            &ctx.user,
            &ctx.memberships,
            &ctx.endpoints,
            &ctx.nodes,
        )
        .map(text_plain_utf8)
        .map_err(|_e| ApiError::internal("failed to build subscription")),
        "clash" => subscription::build_clash_yaml(
            ca_key_pem,
            &ctx.user,
            &ctx.memberships,
            &ctx.endpoints,
            &ctx.nodes,
        )
        .map(text_yaml_utf8)
        .map_err(|_e| ApiError::internal("failed to build subscription")),
        "mihomo" => render_mihomo_subscription(
            ca_key_pem,
            &ctx,
            MihomoRenderMode::Provider,
            &headers,
            &state.config.api_base_url,
            external_resource_mode,
        ),
        _ => Err(ApiError::internal("unreachable subscription format")),
    }
}

async fn get_subscription_mihomo_provider(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
    Path(subscription_token): Path<String>,
    axum::extract::Query(query): axum::extract::Query<SubscriptionQuery>,
) -> Result<Response, ApiError> {
    let ca_key_pem = state
        .cluster_ca_key_pem
        .as_ref()
        .as_ref()
        .ok_or_else(|| ApiError::internal("cluster ca key is not available on this node"))?;
    let ctx = load_subscription_context(&state, &subscription_token).await?;
    render_mihomo_subscription(
        ca_key_pem,
        &ctx,
        MihomoRenderMode::Provider,
        &headers,
        &state.config.api_base_url,
        match query.external_resources.as_deref() {
            None => subscription::MihomoExternalResourceMode::Direct,
            Some("mirror") => subscription::MihomoExternalResourceMode::Mirror,
            Some(_) => {
                return Err(ApiError::invalid_request(
                    "invalid external_resources, expected mirror or omit",
                ));
            }
        },
    )
}

async fn get_subscription_mihomo_provider_system(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
    Path(subscription_token): Path<String>,
) -> Result<Response, ApiError> {
    let ca_key_pem = state
        .cluster_ca_key_pem
        .as_ref()
        .as_ref()
        .ok_or_else(|| ApiError::internal("cluster ca key is not available on this node"))?;
    let ctx = load_subscription_context(&state, &subscription_token).await?;
    render_mihomo_subscription(
        ca_key_pem,
        &ctx,
        MihomoRenderMode::ProviderSystem,
        &headers,
        &state.config.api_base_url,
        subscription::MihomoExternalResourceMode::Direct,
    )
}

#[cfg(test)]
mod cluster_join_tests;
#[cfg(test)]
mod hysteria2_create_tests;
#[cfg(test)]
mod restore_membership_tests;
#[cfg(test)]
mod tests;
