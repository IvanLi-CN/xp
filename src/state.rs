use crate::{
    domain::{
        DomainError, Endpoint, EndpointKind, Node, NodeQuotaReset, QuotaResetSource, RealityDomain,
        User, UserNodeQuota, UserPriorityTier, UserQuotaReset, validate_cycle_day_of_month,
        validate_port, validate_tz_offset_minutes,
    },
    id::new_ulid_string,
    inbound_ip_usage::{GeoLookup, InboundIpMinuteSample, PersistedInboundIpUsage},
    join_session::JoinSession,
    protocol::{
        RealityServerNamesSource, RotateShortIdResult, VlessRealityVisionTcpEndpointMeta,
        normalize_accepted_authorities, rotate_short_ids_in_place, validate_canary_upstream,
        validate_reality_dest, validate_reality_server_name,
    },
    resource_monitoring::ResourcePolicy,
    reverse_mesh::ReverseMeshAssignment,
    state::history_repository::{
        HistoryStorage, INBOUND_IP_USAGE_KEY, STATE_KEY, TCP_CONNECTION_USAGE_KEY, USAGE_KEY,
        control::{
            RepositoryMemberRuntimePatch, RepositoryMembership,
            apply_repository_member_runtime_update, apply_repository_membership,
        },
    },
    tcp_connection_usage::{
        PersistedTcpConnectionUsage, TcpConnectionEndpointView, TcpConnectionMinuteSample,
        TcpConnectionUsageWarning,
    },
    uptime_monitor::{MonitorLifecycle, ServiceMonitor},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::PathBuf,
};
#[cfg(test)]
mod deleted_endpoint_tests;
mod deleted_endpoints;
mod endpoint_meta;
use deleted_endpoints::record_deleted_endpoint;
pub use deleted_endpoints::{DeletedEndpointRecord, DeletedEndpointRegistry};
use endpoint_meta::build_endpoint_meta;
mod command_compat;
mod mesh_gate;
use mesh_gate::{apply_mesh_enabled, default_mesh_enabled};
pub(crate) mod capability_reports;
mod membership_operation;
pub use membership_operation::{
    MembershipOperation, MembershipOperationKind, MembershipOperationPhase,
};
mod config_types;
#[path = "history_repository/mod.rs"]
pub(crate) mod history_repository;
#[path = "history_storage/mod.rs"]
pub(crate) mod history_storage;
mod probe_state;
mod reverse_assignment;
pub use config_types::{
    GeoDbUpdateSettingsCompat, NodeUserEndpointMembership, NodeWeightPolicyConfig,
    UserGlobalWeightConfig, UserMihomoProfile, UserNodeQuotaConfig, UserNodeWeightConfig,
};
pub(crate) use probe_state::encode_node_egress_probe_compat_note;
use probe_state::prune_endpoint_probe_hour_map;
pub use probe_state::{
    EndpointProbeAppendSample, EndpointProbeHistory, EndpointProbeHour, EndpointProbeNodeSample,
    NodeEgressProbeState, NodeSubscriptionRegion,
};
pub const SCHEMA_VERSION: u32 = 14;
const SCHEMA_VERSION_V13: u32 = 13;
const SCHEMA_VERSION_V12: u32 = 12;
const SCHEMA_VERSION_V11: u32 = 11;
const SCHEMA_VERSION_V10: u32 = 10;
const SCHEMA_VERSION_V9: u32 = 9;
const SCHEMA_VERSION_V8: u32 = 8;
const SCHEMA_VERSION_V7: u32 = 7;
const SCHEMA_VERSION_V6: u32 = 6;
const SCHEMA_VERSION_V5: u32 = 5;
const SCHEMA_VERSION_V4: u32 = 4;
pub const USAGE_SCHEMA_VERSION: u32 = 2;
const USAGE_SCHEMA_VERSION_V1: u32 = 1;
const NODE_EGRESS_PROBE_COMPAT_NOOP_PREFIX: &str = "node_egress_probe_state:";
const ENDPOINT_PROBE_HOUR_BUCKET_LIMIT: usize = 24;
/// Migrate any historical state payload into the latest schema (v14).
///
/// This is used by Raft snapshot installation to support upgrades without requiring operators
/// to start an older binary for snapshot/purge first.
pub(crate) fn migrate_state_value_to_latest(
    raw: serde_json::Value,
) -> Result<PersistedState, StoreError> {
    let schema_version = raw
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let mut state = match schema_version {
        SCHEMA_VERSION => serde_json::from_value::<PersistedState>(raw)?,
        SCHEMA_VERSION_V13 => migrate_v13_to_v14(serde_json::from_value::<PersistedState>(raw)?)?,
        SCHEMA_VERSION_V12 => migrate_v13_to_v14(migrate_v12_to_v13(serde_json::from_value::<
            PersistedState,
        >(raw)?)?)?,
        SCHEMA_VERSION_V11 => migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(
            serde_json::from_value::<PersistedState>(raw)?,
        )?)?)?,
        SCHEMA_VERSION_V10 => {
            let v11 = migrate_v10_to_v11(serde_json::from_value::<PersistedState>(raw)?)?;
            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?
        }
        SCHEMA_VERSION_V9 | SCHEMA_VERSION_V8 | SCHEMA_VERSION_V7 | SCHEMA_VERSION_V6
        | SCHEMA_VERSION_V5 | SCHEMA_VERSION_V4 | 3 => {
            let mut legacy: PersistedStateV9Compat = serde_json::from_value(raw)?;
            let migrated = legacy.schema_version != schema_version;
            let _ = migrated;
            legacy = match schema_version {
                3 => migrate_v3_to_v4(legacy)?,
                _ => legacy,
            };
            legacy = if legacy.schema_version == SCHEMA_VERSION_V4 {
                migrate_v4_to_v5(legacy)?
            } else {
                legacy
            };
            legacy = if legacy.schema_version == SCHEMA_VERSION_V5 {
                migrate_v5_to_v6(legacy)?
            } else {
                legacy
            };
            legacy = if legacy.schema_version == SCHEMA_VERSION_V6 {
                migrate_v6_to_v7(legacy)?
            } else {
                legacy
            };
            legacy = if legacy.schema_version == SCHEMA_VERSION_V7 {
                migrate_v7_to_v8(legacy)?
            } else {
                legacy
            };
            let (v10, _mapping, _stats) = migrate_v9_compat_to_v10(legacy)?;
            let v11 = migrate_v10_to_v11(v10)?;
            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?
        }
        2 | 1 => {
            let v2: PersistedStateV2Like = serde_json::from_value(raw)?;
            let v4 = migrate_v2_like_to_v3(v2)?;
            let v5 = migrate_v4_to_v5(v4)?;
            let v6 = migrate_v5_to_v6(v5)?;
            let v7 = migrate_v6_to_v7(v6)?;
            let v8 = migrate_v7_to_v8(v7)?;
            let (v10, _mapping, _stats) = migrate_v9_compat_to_v10(v8)?;
            let v11 = migrate_v10_to_v11(v10)?;
            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?
        }
        got => {
            return Err(StoreError::SchemaVersionMismatch {
                expected: SCHEMA_VERSION,
                got,
            });
        }
    };
    if state.schema_version != SCHEMA_VERSION {
        return Err(StoreError::SchemaVersionMismatch {
            expected: SCHEMA_VERSION,
            got: state.schema_version,
        });
    }
    // Keep the same invariant cleanups as `load_or_init()` so snapshot installs don't
    // resurrect deprecated/invalid indexes.
    for endpoint in state.endpoints.values_mut() {
        if endpoint.kind == EndpointKind::VlessRealityVisionTcp
            && let Some(meta) = endpoint.meta.as_object_mut()
        {
            let _ = meta.remove("public_domain");
        }
    }
    let _ = prune_deleted_nodes_from_endpoint_probe_tracking(&mut state);
    state
        .node_egress_probes
        .retain(|node_id, _| state.nodes.contains_key(node_id));
    state.user_global_weights =
        normalize_user_global_weights(&state, state.user_global_weights.clone());
    state.node_weight_policies =
        normalize_node_weight_policies(&state, state.node_weight_policies.clone());
    state.user_auto_assign_endpoint_kinds = normalize_user_auto_assign_endpoint_kinds(
        &state,
        state.user_auto_assign_endpoint_kinds.clone(),
    );
    state.node_user_endpoint_memberships = normalize_node_user_endpoint_memberships(
        &state,
        state.node_user_endpoint_memberships.clone(),
    );
    state.node_user_endpoint_memberships = build_node_user_endpoint_memberships(&state);
    Ok(state)
}
#[derive(Debug, Clone)]
pub struct StoreInit {
    pub data_dir: PathBuf,
    pub bootstrap_node_id: Option<String>,
    pub bootstrap_node_name: String,
    pub bootstrap_access_host: String,
    pub bootstrap_api_base_url: String,
}
#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    SerdeJson(serde_json::Error),
    Domain(DomainError),
    Migration { message: String },
    SchemaVersionMismatch { expected: u32, got: u32 },
    InvalidJoinSession { message: &'static str },
    InvalidMembershipOperation { message: &'static str },
    ResourcePolicyConflict { current_revision: u64 },
    ResourcePolicyInvalid { message: &'static str },
    InvalidHysteria2Meta { message: String },
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::SerdeJson(e) => write!(f, "json error: {e}"),
            Self::Domain(e) => write!(f, "{e}"),
            Self::Migration { message } => write!(f, "migration error: {message}"),
            Self::SchemaVersionMismatch { expected, got } => {
                write!(f, "schema_version mismatch: expected {expected}, got {got}")
            }
            Self::InvalidJoinSession { message } => write!(f, "invalid join session: {message}"),
            Self::InvalidMembershipOperation { message } => {
                write!(f, "invalid membership operation: {message}")
            }
            Self::ResourcePolicyConflict { current_revision } => write!(
                f,
                "resource policy revision conflict: current revision {current_revision}"
            ),
            Self::ResourcePolicyInvalid { message } => {
                write!(f, "invalid resource policy: {message}")
            }
            Self::InvalidHysteria2Meta { message } => {
                write!(f, "invalid hysteria2 metadata: {message}")
            }
        }
    }
}
impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::SerdeJson(e) => Some(e),
            Self::Domain(e) => Some(e),
            Self::Migration { .. } => None,
            Self::SchemaVersionMismatch { .. } => None,
            Self::InvalidJoinSession { .. } => None,
            Self::InvalidMembershipOperation { .. } => None,
            Self::ResourcePolicyConflict { .. }
            | Self::ResourcePolicyInvalid { .. }
            | Self::InvalidHysteria2Meta { .. } => None,
        }
    }
}
impl From<io::Error> for StoreError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<serde_json::Error> for StoreError {
    fn from(value: serde_json::Error) -> Self {
        Self::SerdeJson(value)
    }
}
impl From<DomainError> for StoreError {
    fn from(value: DomainError) -> Self {
        Self::Domain(value)
    }
}

fn read_history_snapshot(
    storage: &HistoryStorage,
    key: &str,
) -> Result<Option<Vec<u8>>, StoreError> {
    storage.read(key).map_err(|error| StoreError::Migration {
        message: format!("read {key} history storage: {error}"),
    })
}

fn write_history_snapshot(
    storage: &HistoryStorage,
    key: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    storage
        .write(key, bytes)
        .map_err(|error| StoreError::Migration {
            message: format!("write {key} history storage: {error}"),
        })
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MihomoDeliveryMode {
    #[default]
    Legacy,
    Provider,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedState {
    pub schema_version: u32,
    /// Raft-authoritative switch for Reality control-plane Mesh.
    #[serde(default = "default_mesh_enabled")]
    pub mesh_enabled: bool,
    #[serde(skip)]
    pub mihomo_resource_revision: u64,
    #[serde(default)]
    pub mihomo_resource_allow_private_targets: bool,
    #[serde(default)]
    pub nodes: BTreeMap<String, Node>,
    #[serde(default)]
    pub join_sessions: BTreeMap<String, JoinSession>,
    /// Durable, leader-resumable Raft membership work. This field is additive so a newer
    /// snapshot remains readable by an older binary until the capability barrier allows new
    /// command variants to be committed.
    #[serde(default)]
    pub membership_operations: BTreeMap<String, MembershipOperation>,
    #[serde(default)]
    pub endpoints: BTreeMap<String, Endpoint>,
    #[serde(default)]
    pub service_monitors: BTreeMap<String, ServiceMonitor>,
    /// Endpoint probe history (hour buckets, per node).
    ///
    /// Keyed by `endpoint_id`.
    #[serde(default)]
    pub endpoint_probe_history: BTreeMap<String, EndpointProbeHistory>,
    /// Endpoint probe participants keyed by hour bucket.
    ///
    /// Keyed by an hour key like `2026-02-07T12:00:00Z`; values are the `node_id`s that
    /// accepted/started that hour's probe run.
    #[serde(default)]
    pub endpoint_probe_participants_by_hour: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub node_egress_probes: BTreeMap<String, NodeEgressProbeState>,
    /// Signed node self-reports; fallback evidence only when a voter does not answer at all.
    #[serde(default)]
    pub node_capability_reports: BTreeMap<String, crate::capability_evidence::NodeCapabilityReport>,
    #[serde(default)]
    pub users: BTreeMap<String, User>,
    #[serde(default)]
    pub reality_domains: Vec<RealityDomain>,
    #[serde(default)]
    pub user_node_quotas: BTreeMap<String, BTreeMap<String, UserNodeQuotaConfig>>,
    #[serde(default)]
    pub user_node_weights: BTreeMap<String, BTreeMap<String, UserNodeWeightConfig>>,
    #[serde(default)]
    pub user_global_weights: BTreeMap<String, UserGlobalWeightConfig>,
    #[serde(default)]
    pub node_weight_policies: BTreeMap<String, NodeWeightPolicyConfig>,
    #[serde(default)]
    pub node_user_endpoint_memberships: BTreeSet<NodeUserEndpointMembership>,
    #[serde(default)]
    pub user_auto_assign_endpoint_kinds: BTreeMap<String, BTreeSet<EndpointKind>>,
    #[serde(default)]
    pub user_mihomo_profiles: BTreeMap<String, UserMihomoProfile>,
    #[serde(default)]
    pub mihomo_delivery_mode: MihomoDeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_membership: Option<RepositoryMembership>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_policy: Option<serde_json::Value>,
    /// Raft-authoritative reverse relay epoch. Runtime link state is intentionally not persisted.
    #[serde(default)]
    pub reverse_mesh_epoch: u64,
    #[serde(default)]
    pub reverse_mesh_assignments: BTreeMap<String, ReverseMeshAssignment>,
    /// Highest generation ever issued for a target. It is retained when an assignment is
    /// removed so tags, UUIDs and origins are never reused after a membership transition.
    #[serde(default)]
    pub reverse_mesh_generation_counters: BTreeMap<String, u64>,
    /// Compatibility placeholder for rolling upgrades: older binaries may still expect this field
    /// to exist in Raft snapshots/state.json, but newer binaries do not use it at runtime.
    #[serde(default, rename = "geo_db_update_settings")]
    pub geo_db_update_settings_compat: GeoDbUpdateSettingsCompat,
    /// Endpoints whose history subjects must stay hidden after deletion. This is the durable
    /// deletion fact for query-time filtering; connection samples themselves never enter Raft.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deleted_endpoints: DeletedEndpointRegistry,
}

impl PersistedState {
    pub fn empty() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            mesh_enabled: true,
            mihomo_resource_revision: 0,
            mihomo_resource_allow_private_targets: false,
            nodes: BTreeMap::new(),
            join_sessions: BTreeMap::new(),
            membership_operations: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            service_monitors: BTreeMap::new(),
            endpoint_probe_history: BTreeMap::new(),
            endpoint_probe_participants_by_hour: BTreeMap::new(),
            node_egress_probes: BTreeMap::new(),
            node_capability_reports: BTreeMap::new(),
            users: BTreeMap::new(),
            reality_domains: Vec::new(),
            user_node_quotas: BTreeMap::new(),
            user_node_weights: BTreeMap::new(),
            user_global_weights: BTreeMap::new(),
            node_weight_policies: BTreeMap::new(),
            node_user_endpoint_memberships: BTreeSet::new(),
            user_auto_assign_endpoint_kinds: BTreeMap::new(),
            user_mihomo_profiles: BTreeMap::new(),
            mihomo_delivery_mode: MihomoDeliveryMode::Legacy,
            repository_membership: None,
            resource_policy: None,
            reverse_mesh_epoch: 0,
            reverse_mesh_assignments: BTreeMap::new(),
            reverse_mesh_generation_counters: BTreeMap::new(),
            geo_db_update_settings_compat: GeoDbUpdateSettingsCompat::default(),
            deleted_endpoints: BTreeMap::new(),
        }
    }

    pub fn active_membership_operation(&self) -> Option<&MembershipOperation> {
        self.membership_operations
            .values()
            .find(|operation| operation.is_active())
    }
}

/// Legacy persisted state (schema_version <= 9) that still includes `grants`.
///
/// This exists to support state.json + snapshot upgrades without requiring operators to
/// boot an old binary for cleanup.
///
/// TODO(remove-compat): remove once all clusters have upgraded to schema v10 and completed
/// at least one snapshot/purge cycle, then bump schema again (v11).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct PersistedStateV9Compat {
    pub schema_version: u32,
    #[serde(default)]
    pub nodes: BTreeMap<String, Node>,
    #[serde(default)]
    pub endpoints: BTreeMap<String, Endpoint>,
    #[serde(default)]
    pub endpoint_probe_history: BTreeMap<String, EndpointProbeHistory>,
    #[serde(default)]
    pub users: BTreeMap<String, User>,
    #[serde(default)]
    pub grants: BTreeMap<String, LegacyGrantCompat>,
    #[serde(default)]
    pub reality_domains: Vec<RealityDomain>,
    #[serde(default)]
    pub user_node_quotas: BTreeMap<String, BTreeMap<String, UserNodeQuotaConfig>>,
    #[serde(default)]
    pub user_node_weights: BTreeMap<String, BTreeMap<String, UserNodeWeightConfig>>,
    #[serde(default)]
    pub user_global_weights: BTreeMap<String, UserGlobalWeightConfig>,
    #[serde(default)]
    pub node_weight_policies: BTreeMap<String, NodeWeightPolicyConfig>,
    #[serde(default)]
    pub node_user_endpoint_memberships: BTreeSet<NodeUserEndpointMembership>,
}

impl PersistedStateV9Compat {
    fn empty_with_version(schema_version: u32) -> Self {
        Self {
            schema_version,
            nodes: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            endpoint_probe_history: BTreeMap::new(),
            users: BTreeMap::new(),
            grants: BTreeMap::new(),
            reality_domains: Vec::new(),
            user_node_quotas: BTreeMap::new(),
            user_node_weights: BTreeMap::new(),
            user_global_weights: BTreeMap::new(),
            node_weight_policies: BTreeMap::new(),
            node_user_endpoint_memberships: BTreeSet::new(),
        }
    }
}

pub fn membership_key(user_id: &str, endpoint_id: &str) -> String {
    format!("{user_id}::{endpoint_id}")
}

pub fn membership_xray_email(user_id: &str, endpoint_id: &str) -> String {
    format!("m:{}", membership_key(user_id, endpoint_id))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CyclePolicyDefaultV2 {
    ByUser,
    ByNode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CyclePolicyV2 {
    InheritUser,
    ByUser,
    ByNode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct UserV2 {
    user_id: String,
    display_name: String,
    subscription_token: String,
    cycle_policy_default: CyclePolicyDefaultV2,
    cycle_day_of_month_default: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct GrantV2 {
    grant_id: String,
    user_id: String,
    endpoint_id: String,
    #[serde(default)]
    group_name: Option<String>,
    enabled: bool,
    quota_limit_bytes: u64,
    cycle_policy: CyclePolicyV2,
    cycle_day_of_month: Option<u8>,
    note: Option<String>,
    #[serde(default)]
    credentials: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedStateV2Like {
    schema_version: u32,
    #[serde(default)]
    nodes: BTreeMap<String, Node>,
    #[serde(default)]
    endpoints: BTreeMap<String, Endpoint>,
    #[serde(default)]
    users: BTreeMap<String, UserV2>,
    #[serde(default)]
    grants: BTreeMap<String, GrantV2>,
    #[serde(default)]
    user_node_quotas: BTreeMap<String, BTreeMap<String, u64>>,
}

fn migrate_v2_like_to_v3(
    input: PersistedStateV2Like,
) -> Result<PersistedStateV9Compat, StoreError> {
    let PersistedStateV2Like {
        schema_version: _,
        nodes,
        endpoints,
        users,
        grants,
        user_node_quotas,
    } = input;

    let users_v2 = users;

    let mut out = PersistedStateV9Compat::empty_with_version(SCHEMA_VERSION_V4);
    out.nodes = nodes;
    out.endpoints = endpoints;

    // Users: cycle_* -> quota_reset (monthly@day, tz=UTC+8).
    for (user_id, user) in &users_v2 {
        validate_cycle_day_of_month(user.cycle_day_of_month_default).map_err(StoreError::Domain)?;
        out.users.insert(
            user_id.clone(),
            User {
                user_id: user.user_id.clone(),
                display_name: user.display_name.clone(),
                subscription_token: user.subscription_token.clone(),
                credential_epoch: 0,
                priority_tier: Default::default(),
                quota_reset: UserQuotaReset::Monthly {
                    day_of_month: user.cycle_day_of_month_default,
                    tz_offset_minutes: 480,
                },
            },
        );
    }

    // Preserve explicit user-node quotas (quota only; reset source migrated below).
    for (user_id, nodes) in user_node_quotas {
        for (node_id, quota_limit_bytes) in nodes {
            out.user_node_quotas
                .entry(user_id.clone())
                .or_default()
                .insert(
                    node_id,
                    UserNodeQuotaConfig {
                        quota_limit_bytes: Some(quota_limit_bytes),
                        // In v2 this field did not exist; seed with the default and allow it to be
                        // overridden based on grants later in this migration.
                        quota_reset_source: QuotaResetSource::User,
                    },
                );
        }
    }

    let mut seen_pairs = std::collections::BTreeSet::<(String, String)>::new();
    let mut node_day_by_node_id = std::collections::BTreeMap::<String, u8>::new();

    for (_grant_id, grant) in grants {
        let endpoint =
            out.endpoints
                .get(&grant.endpoint_id)
                .ok_or_else(|| StoreError::Migration {
                    message: format!("missing endpoint for grant_id={}", grant.grant_id),
                })?;
        let node_id = endpoint.node_id.clone();

        let (effective_source, effective_day) = match grant.cycle_policy {
            CyclePolicyV2::InheritUser => {
                let user = users_v2
                    .get(&grant.user_id)
                    .ok_or_else(|| StoreError::Migration {
                        message: format!("missing user for grant_id={}", grant.grant_id),
                    })?;
                let source = match user.cycle_policy_default {
                    CyclePolicyDefaultV2::ByUser => QuotaResetSource::User,
                    CyclePolicyDefaultV2::ByNode => QuotaResetSource::Node,
                };
                (source, user.cycle_day_of_month_default)
            }
            CyclePolicyV2::ByUser => (
                QuotaResetSource::User,
                grant
                    .cycle_day_of_month
                    .ok_or_else(|| StoreError::Migration {
                        message: format!(
                            "missing cycle_day_of_month for grant_id={} (cycle_policy=by_user)",
                            grant.grant_id
                        ),
                    })?,
            ),
            CyclePolicyV2::ByNode => (
                QuotaResetSource::Node,
                grant
                    .cycle_day_of_month
                    .ok_or_else(|| StoreError::Migration {
                        message: format!(
                            "missing cycle_day_of_month for grant_id={} (cycle_policy=by_node)",
                            grant.grant_id
                        ),
                    })?,
            ),
        };

        validate_cycle_day_of_month(effective_day).map_err(StoreError::Domain)?;

        if effective_source == QuotaResetSource::Node {
            match node_day_by_node_id.get(&node_id) {
                Some(existing) if *existing != effective_day => {
                    return Err(StoreError::Migration {
                        message: format!(
                            "conflicting node day_of_month for node_id={node_id}: {existing} vs {effective_day}"
                        ),
                    });
                }
                None => {
                    node_day_by_node_id.insert(node_id.clone(), effective_day);
                }
                _ => {}
            }
        }

        let pair = (grant.user_id.clone(), grant.endpoint_id.clone());
        if !seen_pairs.insert(pair.clone()) {
            return Err(StoreError::Migration {
                message: format!(
                    "duplicate (user_id, endpoint_id) detected: user_id={} endpoint_id={}",
                    pair.0, pair.1
                ),
            });
        }

        let cfg_effective_source = effective_source.clone();
        let cfg = out
            .user_node_quotas
            .entry(grant.user_id.clone())
            .or_default()
            .entry(node_id.clone())
            .or_insert(UserNodeQuotaConfig {
                quota_limit_bytes: None,
                quota_reset_source: cfg_effective_source,
            });
        // If this config came from the legacy v2 `user_node_quotas` map, its `quota_reset_source`
        // was seeded with the default and should be replaced with the effective source derived
        // from grants.
        if cfg.quota_limit_bytes.is_some() && cfg.quota_reset_source == QuotaResetSource::User {
            cfg.quota_reset_source = effective_source.clone();
        }
        if cfg.quota_reset_source != effective_source {
            return Err(StoreError::Migration {
                message: format!(
                    "conflicting quota_reset_source for user_id={} node_id={}: {:?} vs {:?}",
                    grant.user_id, node_id, cfg.quota_reset_source, effective_source
                ),
            });
        }

        out.grants.insert(
            grant.grant_id.clone(),
            LegacyGrantCompat {
                grant_id: grant.grant_id,
                user_id: grant.user_id,
                endpoint_id: grant.endpoint_id,
                enabled: grant.enabled,
            },
        );
    }

    for (node_id, node) in out.nodes.iter_mut() {
        let day = node_day_by_node_id.get(node_id).copied().unwrap_or(1);
        node.quota_reset = NodeQuotaReset::Monthly {
            day_of_month: day,
            tz_offset_minutes: None,
        };
    }

    Ok(out)
}

fn migrate_v3_to_v4(
    mut input: PersistedStateV9Compat,
) -> Result<PersistedStateV9Compat, StoreError> {
    if input.schema_version != 3 {
        return Err(StoreError::Migration {
            message: format!(
                "unexpected schema version for v3->v4 migration: {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION_V4;
    Ok(input)
}

fn default_seed_reality_domains() -> Vec<RealityDomain> {
    // Deterministic IDs: avoid cluster divergence when seeding during migrations.
    vec![
        RealityDomain {
            domain_id: "seed_cdn_a_example_test".to_string(),
            server_name: "cdn-a.example.test".to_string(),
            disabled_node_ids: BTreeSet::new(),
        },
        RealityDomain {
            domain_id: "seed_cdn_b_example_test".to_string(),
            server_name: "cdn-b.example.test".to_string(),
            disabled_node_ids: BTreeSet::new(),
        },
        RealityDomain {
            domain_id: "seed_download_example_com".to_string(),
            server_name: "download.example.com".to_string(),
            disabled_node_ids: BTreeSet::new(),
        },
    ]
}

fn migrate_v4_to_v5(
    mut input: PersistedStateV9Compat,
) -> Result<PersistedStateV9Compat, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V4 {
        return Err(StoreError::Migration {
            message: format!(
                "unexpected schema version for v4->v5 migration: {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION_V5;
    if input.reality_domains.is_empty() {
        input.reality_domains = default_seed_reality_domains();
    }
    Ok(input)
}

fn build_node_user_endpoint_memberships(
    state: &PersistedState,
) -> BTreeSet<NodeUserEndpointMembership> {
    let mut out = normalize_node_user_endpoint_memberships(
        state,
        state.node_user_endpoint_memberships.clone(),
    );

    for (user_id, kinds) in state.user_auto_assign_endpoint_kinds.iter() {
        if !state.users.contains_key(user_id) {
            continue;
        }
        for endpoint in state.endpoints.values() {
            if !kinds.contains(&endpoint.kind) {
                continue;
            }
            out.insert(NodeUserEndpointMembership {
                user_id: user_id.clone(),
                node_id: endpoint.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            });
        }
    }

    out
}

fn normalize_node_user_endpoint_memberships(
    state: &PersistedState,
    memberships: BTreeSet<NodeUserEndpointMembership>,
) -> BTreeSet<NodeUserEndpointMembership> {
    let mut out = BTreeSet::new();
    for membership in memberships {
        if !state.users.contains_key(&membership.user_id) {
            continue;
        }
        let Some(endpoint) = state.endpoints.get(&membership.endpoint_id) else {
            continue;
        };
        // `node_id` is a redundant index; it must always follow the endpoint's node_id.
        out.insert(NodeUserEndpointMembership {
            user_id: membership.user_id,
            node_id: endpoint.node_id.clone(),
            endpoint_id: membership.endpoint_id,
        });
    }
    out
}

fn normalize_user_auto_assign_endpoint_kinds(
    state: &PersistedState,
    auto_assign: BTreeMap<String, BTreeSet<EndpointKind>>,
) -> BTreeMap<String, BTreeSet<EndpointKind>> {
    let mut out = BTreeMap::new();
    for (user_id, kinds) in auto_assign {
        if !state.users.contains_key(&user_id) {
            continue;
        }
        if !kinds.is_empty() {
            out.insert(user_id, kinds);
        }
    }
    out
}

fn infer_auto_assign_endpoint_kinds_for_user(
    state: &PersistedState,
    endpoint_ids: &BTreeSet<String>,
) -> BTreeSet<EndpointKind> {
    let mut endpoint_ids_by_kind = BTreeMap::<EndpointKind, BTreeSet<String>>::new();
    for endpoint in state.endpoints.values() {
        endpoint_ids_by_kind
            .entry(endpoint.kind.clone())
            .or_default()
            .insert(endpoint.endpoint_id.clone());
    }

    endpoint_ids_by_kind
        .into_iter()
        .filter_map(|(kind, kind_endpoint_ids)| {
            if kind_endpoint_ids.is_empty() || !kind_endpoint_ids.is_subset(endpoint_ids) {
                return None;
            }
            Some(kind)
        })
        .collect()
}

fn infer_user_auto_assign_endpoint_kinds(
    state: &PersistedState,
) -> BTreeMap<String, BTreeSet<EndpointKind>> {
    let mut endpoint_ids_by_user = BTreeMap::<String, BTreeSet<String>>::new();
    for membership in state.node_user_endpoint_memberships.iter() {
        endpoint_ids_by_user
            .entry(membership.user_id.clone())
            .or_default()
            .insert(membership.endpoint_id.clone());
    }

    let mut out = BTreeMap::new();
    for user_id in state.users.keys() {
        let endpoint_ids = endpoint_ids_by_user.remove(user_id).unwrap_or_default();
        let kinds = infer_auto_assign_endpoint_kinds_for_user(state, &endpoint_ids);
        if !kinds.is_empty() {
            out.insert(user_id.clone(), kinds);
        }
    }
    out
}

pub(super) fn sync_node_user_endpoint_memberships(state: &mut PersistedState) {
    state.user_auto_assign_endpoint_kinds = normalize_user_auto_assign_endpoint_kinds(
        state,
        state.user_auto_assign_endpoint_kinds.clone(),
    );
    state.node_user_endpoint_memberships = build_node_user_endpoint_memberships(state);
}

fn prune_deleted_nodes_from_endpoint_probe_tracking(state: &mut PersistedState) -> bool {
    let known_node_ids = state.nodes.keys().cloned().collect::<BTreeSet<_>>();
    let mut changed = false;

    for history in state.endpoint_probe_history.values_mut() {
        for bucket in history.hours.values_mut() {
            let before = bucket.by_node.len();
            bucket
                .by_node
                .retain(|node_id, _sample| known_node_ids.contains(node_id));
            changed |= before != bucket.by_node.len();
        }
        let before = history.hours.len();
        history
            .hours
            .retain(|_hour, bucket| !bucket.by_node.is_empty());
        changed |= before != history.hours.len();
    }
    let before = state.endpoint_probe_history.len();
    state
        .endpoint_probe_history
        .retain(|_endpoint_id, history| !history.hours.is_empty());
    changed |= before != state.endpoint_probe_history.len();

    for participants in state.endpoint_probe_participants_by_hour.values_mut() {
        let before = participants.len();
        participants.retain(|node_id| known_node_ids.contains(node_id));
        changed |= before != participants.len();
    }
    let before = state.endpoint_probe_participants_by_hour.len();
    state
        .endpoint_probe_participants_by_hour
        .retain(|_hour, participants| !participants.is_empty());
    changed |= before != state.endpoint_probe_participants_by_hour.len();

    changed
}

fn build_node_user_endpoint_memberships_from_legacy_grants(
    state: &PersistedStateV9Compat,
) -> BTreeSet<NodeUserEndpointMembership> {
    let mut out = BTreeSet::new();
    for grant in state.grants.values() {
        let Some(endpoint) = state.endpoints.get(&grant.endpoint_id) else {
            continue;
        };
        if !state.users.contains_key(&grant.user_id) {
            continue;
        }
        out.insert(NodeUserEndpointMembership {
            user_id: grant.user_id.clone(),
            node_id: endpoint.node_id.clone(),
            endpoint_id: endpoint.endpoint_id.clone(),
        });
    }
    out
}
fn migrate_v5_to_v6(
    mut input: PersistedStateV9Compat,
) -> Result<PersistedStateV9Compat, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V5 {
        return Err(StoreError::Migration {
            message: format!(
                "unexpected schema version for v5->v6 migration: {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION_V6;
    Ok(input)
}

fn migrate_v6_to_v7(
    mut input: PersistedStateV9Compat,
) -> Result<PersistedStateV9Compat, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V6 {
        return Err(StoreError::Migration {
            message: format!(
                "unexpected schema version for v6->v7 migration: {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION_V7;
    input.node_user_endpoint_memberships =
        build_node_user_endpoint_memberships_from_legacy_grants(&input);
    Ok(input)
}

fn migrate_v7_to_v8(
    mut input: PersistedStateV9Compat,
) -> Result<PersistedStateV9Compat, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V7 {
        return Err(StoreError::Migration {
            message: format!(
                "unexpected schema version for v7->v8 migration: {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION_V8;
    // Backward-compat: old schema only had node-scoped weights; treat nodes with any explicit
    // per-user node weight as "node override mode".
    for node_weights in input.user_node_weights.values() {
        for node_id in node_weights.keys() {
            input
                .node_weight_policies
                .entry(node_id.clone())
                .or_insert(NodeWeightPolicyConfig {
                    inherit_global: false,
                });
        }
    }
    Ok(input)
}

#[derive(Debug, Default, Clone)]
struct MigrateV9ToV10Stats {
    grants_total: usize,
    grants_orphan_dropped: usize,
    memberships_created: usize,
    memberships_deduped: usize,
    user_node_quotas_cleared: usize,
}

fn migrate_v10_to_v11(mut input: PersistedState) -> Result<PersistedState, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V10 {
        return Err(StoreError::Migration {
            message: format!(
                "expected v10 state during migration, got schema_version {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION_V11;
    Ok(input)
}

fn migrate_v11_to_v12(mut input: PersistedState) -> Result<PersistedState, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V11 {
        return Err(StoreError::Migration {
            message: format!(
                "expected v11 state during migration, got schema_version {}",
                input.schema_version
            ),
        });
    }
    input.node_user_endpoint_memberships = normalize_node_user_endpoint_memberships(
        &input,
        input.node_user_endpoint_memberships.clone(),
    );
    input.user_auto_assign_endpoint_kinds = infer_user_auto_assign_endpoint_kinds(&input);
    input.schema_version = SCHEMA_VERSION_V12;
    sync_node_user_endpoint_memberships(&mut input);
    Ok(input)
}

fn migrate_v12_to_v13(mut input: PersistedState) -> Result<PersistedState, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V12 {
        return Err(StoreError::Migration {
            message: format!(
                "expected v12 state during migration, got schema_version {}",
                input.schema_version
            ),
        });
    }
    // The Reverse Mesh epoch is intentionally behind the schema barrier. Older binaries must
    // reject this state rather than silently rolling back after the first assignment is written.
    input.schema_version = SCHEMA_VERSION_V13;
    Ok(input)
}

fn migrate_v13_to_v14(mut input: PersistedState) -> Result<PersistedState, StoreError> {
    if input.schema_version != SCHEMA_VERSION_V13 {
        return Err(StoreError::Migration {
            message: format!(
                "expected v13 state during migration, got schema_version {}",
                input.schema_version
            ),
        });
    }
    input.schema_version = SCHEMA_VERSION;
    Ok(input)
}

fn migrate_v9_compat_to_v10(
    input: PersistedStateV9Compat,
) -> Result<
    (
        PersistedState,
        BTreeMap<String, String>,
        MigrateV9ToV10Stats,
    ),
    StoreError,
> {
    let mut stats = MigrateV9ToV10Stats {
        grants_total: input.grants.len(),
        user_node_quotas_cleared: input.user_node_quotas.values().map(|m| m.len()).sum(),
        ..Default::default()
    };

    let mut out = PersistedState::empty();
    out.schema_version = SCHEMA_VERSION_V10;
    out.nodes = input.nodes;
    out.endpoints = input.endpoints;
    out.endpoint_probe_history = input.endpoint_probe_history;
    out.users = input.users;
    out.reality_domains = input.reality_domains;
    // Hard cut: disable historical static overrides.
    out.user_node_quotas = BTreeMap::new();
    out.user_node_weights = input.user_node_weights;
    out.user_global_weights = input.user_global_weights;
    out.node_weight_policies = input.node_weight_policies;

    let mut grant_id_to_membership_key = BTreeMap::<String, String>::new();
    let mut membership_by_pair = BTreeMap::<(String, String), NodeUserEndpointMembership>::new();

    for (grant_id, grant) in input.grants {
        if !out.users.contains_key(&grant.user_id) {
            stats.grants_orphan_dropped += 1;
            continue;
        }
        let Some(endpoint) = out.endpoints.get(&grant.endpoint_id) else {
            stats.grants_orphan_dropped += 1;
            continue;
        };

        grant_id_to_membership_key
            .insert(grant_id, membership_key(&grant.user_id, &grant.endpoint_id));

        let pair_key = (grant.user_id.clone(), grant.endpoint_id.clone());
        let existed = membership_by_pair.contains_key(&pair_key);
        membership_by_pair
            .entry(pair_key)
            .or_insert_with(|| NodeUserEndpointMembership {
                user_id: grant.user_id.clone(),
                node_id: endpoint.node_id.clone(),
                endpoint_id: grant.endpoint_id.clone(),
            });
        if existed {
            stats.memberships_deduped += 1;
        }
    }

    out.node_user_endpoint_memberships = membership_by_pair.into_values().collect();
    stats.memberships_created = out.node_user_endpoint_memberships.len();

    // Normalize node_id indexes to match endpoints.
    sync_node_user_endpoint_memberships(&mut out);

    Ok((out, grant_id_to_membership_key, stats))
}

#[derive(Debug, Default, Clone)]
struct MigrateUsageV1ToV2Stats {
    grants_total: usize,
    grants_mapped: usize,
    grants_dropped_no_mapping: usize,
    memberships_created: usize,
    memberships_dropped_not_in_state: usize,
}

fn migrate_usage_v1_to_v2(
    input: PersistedUsageV1Compat,
    grant_id_to_membership_key: &BTreeMap<String, String>,
    allowed_membership_keys: &BTreeSet<String>,
) -> (PersistedUsage, MigrateUsageV1ToV2Stats) {
    let mut stats = MigrateUsageV1ToV2Stats {
        grants_total: input.grants.len(),
        ..Default::default()
    };

    let mut grouped = BTreeMap::<String, Vec<GrantUsageV1Compat>>::new();
    for (grant_id, usage) in input.grants {
        let Some(membership_key) = grant_id_to_membership_key.get(&grant_id) else {
            stats.grants_dropped_no_mapping += 1;
            continue;
        };
        stats.grants_mapped += 1;
        grouped
            .entry(membership_key.clone())
            .or_default()
            .push(usage);
    }

    let mut out = PersistedUsage {
        schema_version: USAGE_SCHEMA_VERSION,
        memberships: BTreeMap::new(),
        user_node_pacing: input.user_node_pacing,
        node_pacing: input.node_pacing,
        user_credential_epochs_applied: BTreeMap::new(),
        endpoint_users_applied: BTreeMap::new(),
    };

    for (membership_key, entries) in grouped {
        if !allowed_membership_keys.contains(&membership_key) {
            stats.memberships_dropped_not_in_state += 1;
            continue;
        }

        // Effective window is picked from the entry with max last_seen_at.
        let mut effective_start = String::new();
        let mut effective_end = String::new();
        let mut max_seen = None::<String>;
        for e in entries.iter() {
            if max_seen
                .as_deref()
                .is_none_or(|prev| e.last_seen_at.as_str() > prev)
            {
                max_seen = Some(e.last_seen_at.clone());
                effective_start = e.cycle_start_at.clone();
                effective_end = e.cycle_end_at.clone();
            }
        }

        let mut used_bytes = 0u64;
        let mut quota_banned = false;
        let mut quota_banned_at = None::<String>;
        let mut last_seen_at = String::new();

        for e in entries.iter() {
            if e.last_seen_at > last_seen_at {
                last_seen_at = e.last_seen_at.clone();
            }
            if e.cycle_start_at != effective_start || e.cycle_end_at != effective_end {
                continue;
            }

            used_bytes = used_bytes.saturating_add(e.used_bytes);
            quota_banned = quota_banned || e.quota_banned;
            if let Some(at) = &e.quota_banned_at
                && quota_banned_at
                    .as_deref()
                    .is_none_or(|prev| at.as_str() > prev)
            {
                quota_banned_at = Some(at.clone());
            }
        }

        out.memberships.insert(
            membership_key,
            MembershipUsage {
                cycle_start_at: effective_start,
                cycle_end_at: effective_end,
                used_bytes,
                // Force a baseline rebuild on the new email key to avoid negative deltas.
                last_uplink_total: 0,
                last_downlink_total: 0,
                last_seen_at,
                quota_banned,
                quota_banned_at,
            },
        );
    }

    stats.memberships_created = out.memberships.len();
    (out, stats)
}

fn normalize_user_global_weights(
    state: &PersistedState,
    global_weights: BTreeMap<String, UserGlobalWeightConfig>,
) -> BTreeMap<String, UserGlobalWeightConfig> {
    let mut out = BTreeMap::new();
    for (user_id, cfg) in global_weights {
        if state.users.contains_key(&user_id) {
            out.insert(user_id, cfg);
        }
    }
    out
}

fn normalize_node_weight_policies(
    state: &PersistedState,
    node_policies: BTreeMap<String, NodeWeightPolicyConfig>,
) -> BTreeMap<String, NodeWeightPolicyConfig> {
    let mut out = BTreeMap::new();
    for (node_id, cfg) in node_policies {
        if state.nodes.contains_key(&node_id) {
            out.insert(node_id, cfg);
        }
    }
    out
}
#[cfg(test)]
mod migrate_tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn migrate_test_user(user_id: &str) -> User {
        User {
            user_id: user_id.to_string(),
            display_name: user_id.to_string(),
            subscription_token: xp_test_fixtures::label_sub_user1().to_owned(),
            credential_epoch: 0,
            priority_tier: UserPriorityTier::P2,
            quota_reset: UserQuotaReset::default(),
        }
    }

    fn migrate_test_node(_node_id: &str) -> Node {
        Node {
            node_id: xp_test_fixtures::label_node1().to_owned(),
            node_name: xp_test_fixtures::label_node1().to_owned(),
            access_host: xp_test_fixtures::address_loopback().to_owned(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            quota_limit_bytes: 0,
            quota_reset: NodeQuotaReset::default(),
        }
    }

    fn migrate_test_ss_endpoint_one() -> Endpoint {
        Endpoint {
            endpoint_id: xp_test_fixtures::label_ss1().to_owned(),
            node_id: xp_test_fixtures::label_node1().to_owned(),
            tag: xp_test_fixtures::label_ss1().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 10_000,
            meta: serde_json::json!({}),
        }
    }

    fn migrate_test_ss_endpoint_two() -> Endpoint {
        Endpoint {
            endpoint_id: xp_test_fixtures::label_ss2().to_owned(),
            node_id: xp_test_fixtures::label_node1().to_owned(),
            tag: xp_test_fixtures::label_ss2().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 10_000,
            meta: serde_json::json!({}),
        }
    }

    #[test]
    fn migrate_v2_like_to_v3_overrides_seeded_quota_reset_source_from_grants() {
        let node_id = "node_1".to_string();
        let endpoint_id = "endpoint_1".to_string();
        let user_id = "user_1".to_string();

        let mut nodes = BTreeMap::new();
        nodes.insert(
            node_id.clone(),
            Node {
                node_id: xp_test_fixtures::label_node1().to_owned(),
                node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
                access_host: xp_test_fixtures::subscription_host_empty().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );

        let mut endpoints = BTreeMap::new();
        endpoints.insert(
            endpoint_id.clone(),
            Endpoint {
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
                tag: xp_test_fixtures::endpoint_tag_fixturetest().to_owned(),
                kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 12345,
                meta: serde_json::json!({}),
            },
        );

        let mut users = BTreeMap::new();
        users.insert(
            user_id.clone(),
            UserV2 {
                user_id: user_id.clone(),
                display_name: "alice".to_string(),
                subscription_token: xp_test_fixtures::primary_token().to_owned(),
                cycle_policy_default: CyclePolicyDefaultV2::ByUser,
                cycle_day_of_month_default: 1,
            },
        );

        let mut grants = BTreeMap::new();
        grants.insert(
            "grant_1".to_string(),
            GrantV2 {
                grant_id: "grant_1".to_string(),
                user_id: user_id.clone(),
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                group_name: None,
                enabled: true,
                quota_limit_bytes: 123,
                cycle_policy: CyclePolicyV2::ByNode,
                cycle_day_of_month: Some(1),
                note: None,
                credentials: serde_json::json!({}),
            },
        );

        let mut user_node_quotas = BTreeMap::new();
        user_node_quotas
            .entry(user_id.clone())
            .or_insert_with(BTreeMap::new)
            .insert(node_id.clone(), 456);

        let v2 = PersistedStateV2Like {
            schema_version: 2,
            nodes,
            endpoints,
            users,
            grants,
            user_node_quotas,
        };

        let v3 = migrate_v2_like_to_v3(v2).expect("migration should succeed");
        let cfg = v3
            .user_node_quotas
            .get(&user_id)
            .and_then(|m| m.get(&node_id))
            .expect("user node quota cfg should exist");

        assert_eq!(cfg.quota_limit_bytes, Some(456));
        assert_eq!(cfg.quota_reset_source, QuotaResetSource::Node);
    }

    #[test]
    fn migrate_v4_to_v5_seeds_reality_domains_when_empty() {
        let mut v4 = PersistedStateV9Compat::empty_with_version(SCHEMA_VERSION_V4);
        v4.reality_domains = Vec::new();

        let v5 = migrate_v4_to_v5(v4).expect("migration should succeed");
        assert_eq!(v5.schema_version, SCHEMA_VERSION_V5);
        assert_eq!(v5.reality_domains, default_seed_reality_domains());
    }

    #[test]
    fn migrate_v4_to_v5_does_not_override_existing_reality_domains() {
        let mut v4 = PersistedStateV9Compat::empty_with_version(SCHEMA_VERSION_V4);
        v4.reality_domains = vec![RealityDomain {
            domain_id: "custom_1".to_string(),
            server_name: "example.com".to_string(),
            disabled_node_ids: BTreeSet::new(),
        }];

        let v5 = migrate_v4_to_v5(v4).expect("migration should succeed");
        assert_eq!(v5.schema_version, SCHEMA_VERSION_V5);
        assert_eq!(v5.reality_domains.len(), 1);
        assert_eq!(v5.reality_domains[0].domain_id, "custom_1");
        assert_eq!(v5.reality_domains[0].server_name, "example.com");
    }

    #[test]
    fn migrate_v6_to_v7_seeds_node_user_endpoint_memberships_from_grants() {
        let mut v6 = PersistedStateV9Compat::empty_with_version(SCHEMA_VERSION_V6);
        v6.users.insert(
            "user_1".to_string(),
            User {
                user_id: "user_1".to_string(),
                display_name: "alice".to_string(),
                subscription_token: xp_test_fixtures::label_sub1().to_owned(),
                credential_epoch: 0,
                priority_tier: UserPriorityTier::P2,
                quota_reset: UserQuotaReset::default(),
            },
        );
        v6.nodes.insert(
            "node_1".to_string(),
            Node {
                node_id: xp_test_fixtures::label_node1().to_owned(),
                node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
                access_host: xp_test_fixtures::address_loopback().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        v6.endpoints.insert(
            "endpoint_1".to_string(),
            Endpoint {
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
                tag: xp_test_fixtures::primary_endpoint_tag().to_owned(),
                kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 12345,
                meta: serde_json::json!({}),
            },
        );
        v6.grants.insert(
            "grant_1".to_string(),
            LegacyGrantCompat {
                grant_id: "grant_1".to_string(),
                user_id: "user_1".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                enabled: true,
            },
        );

        let v7 = migrate_v6_to_v7(v6).expect("migration should succeed");
        assert_eq!(v7.schema_version, SCHEMA_VERSION_V7);
        assert!(
            v7.node_user_endpoint_memberships
                .contains(&NodeUserEndpointMembership {
                    user_id: "user_1".to_string(),
                    node_id: "node_1".to_string(),
                    endpoint_id: "endpoint_1".to_string(),
                })
        );
    }

    #[test]
    fn migrate_v7_to_v8_keeps_existing_weights_and_sets_latest_schema() {
        let mut v7 = PersistedStateV9Compat::empty_with_version(SCHEMA_VERSION_V7);
        v7.users.insert(
            "user_1".to_string(),
            User {
                user_id: "user_1".to_string(),
                display_name: "alice".to_string(),
                subscription_token: xp_test_fixtures::label_sub1().to_owned(),
                credential_epoch: 0,
                priority_tier: UserPriorityTier::P2,
                quota_reset: UserQuotaReset::default(),
            },
        );
        v7.user_global_weights
            .insert("user_1".to_string(), UserGlobalWeightConfig { weight: 135 });

        let v8 = migrate_v7_to_v8(v7).expect("migration should succeed");
        assert_eq!(v8.schema_version, SCHEMA_VERSION_V8);
        assert_eq!(
            v8.user_global_weights.get("user_1"),
            Some(&UserGlobalWeightConfig { weight: 135 })
        );
    }

    #[test]
    fn migrate_v9_compat_to_v10_extracts_memberships_and_clears_user_node_quotas() {
        let mut v9 = PersistedStateV9Compat::empty_with_version(SCHEMA_VERSION_V9);

        v9.users.insert(
            "user_1".to_string(),
            User {
                user_id: "user_1".to_string(),
                display_name: "alice".to_string(),
                subscription_token: xp_test_fixtures::label_sub1().to_owned(),
                credential_epoch: 0,
                priority_tier: UserPriorityTier::P2,
                quota_reset: UserQuotaReset::default(),
            },
        );
        v9.nodes.insert(
            "node_1".to_string(),
            Node {
                node_id: xp_test_fixtures::label_node1().to_owned(),
                node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
                access_host: xp_test_fixtures::address_loopback().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: NodeQuotaReset::default(),
            },
        );
        v9.endpoints.insert(
            "endpoint_1".to_string(),
            Endpoint {
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
                tag: xp_test_fixtures::primary_endpoint_tag().to_owned(),
                kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                port: 12345,
                meta: serde_json::json!({}),
            },
        );

        v9.grants.insert(
            "grant_0".to_string(),
            LegacyGrantCompat {
                grant_id: "grant_0".to_string(),
                user_id: "user_1".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                enabled: true,
            },
        );
        v9.grants.insert(
            "grant_1".to_string(),
            LegacyGrantCompat {
                grant_id: "grant_1".to_string(),
                user_id: "user_1".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                enabled: false,
            },
        );
        v9.grants.insert(
            "grant_orphan_user".to_string(),
            LegacyGrantCompat {
                grant_id: "grant_orphan_user".to_string(),
                user_id: "user_missing".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
                enabled: true,
            },
        );
        v9.grants.insert(
            "grant_orphan_endpoint".to_string(),
            LegacyGrantCompat {
                grant_id: "grant_orphan_endpoint".to_string(),
                user_id: "user_1".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint_missing().to_owned(),
                enabled: true,
            },
        );

        v9.user_node_quotas.insert(
            "user_1".to_string(),
            BTreeMap::from([(
                "node_missing".to_string(),
                UserNodeQuotaConfig {
                    quota_limit_bytes: Some(123),
                    quota_reset_source: QuotaResetSource::User,
                },
            )]),
        );
        v9.user_node_quotas.insert(
            "user_missing".to_string(),
            BTreeMap::from([(
                "node_1".to_string(),
                UserNodeQuotaConfig {
                    quota_limit_bytes: Some(321),
                    quota_reset_source: QuotaResetSource::User,
                },
            )]),
        );

        let (v10, mapping, stats) = migrate_v9_compat_to_v10(v9).expect("migration should succeed");
        assert_eq!(v10.schema_version, SCHEMA_VERSION_V10);
        assert!(v10.user_node_quotas.is_empty());
        assert_eq!(v10.node_user_endpoint_memberships.len(), 1);
        assert_eq!(
            mapping.get("grant_0"),
            Some(&"user_1::endpoint_1".to_string())
        );
        assert_eq!(
            mapping.get("grant_1"),
            Some(&"user_1::endpoint_1".to_string())
        );
        assert!(!mapping.contains_key("grant_orphan_user"));
        assert!(!mapping.contains_key("grant_orphan_endpoint"));
        assert_eq!(stats.grants_total, 4);
        assert_eq!(stats.grants_orphan_dropped, 2);
        assert_eq!(stats.memberships_created, 1);
        assert_eq!(stats.memberships_deduped, 1);
        assert_eq!(stats.user_node_quotas_cleared, 2);
    }

    #[test]
    fn migrate_v11_to_v12_infers_auto_assign_endpoint_kinds() {
        let mut v11 = PersistedState::empty();
        v11.schema_version = SCHEMA_VERSION_V11;
        v11.users
            .insert("user_all".to_string(), migrate_test_user("user_all"));
        v11.users
            .insert("user_subset".to_string(), migrate_test_user("user_subset"));
        v11.nodes
            .insert("node_1".to_string(), migrate_test_node("node_1"));
        v11.endpoints
            .insert("ss_1".to_string(), migrate_test_ss_endpoint_one());
        v11.endpoints
            .insert("ss_2".to_string(), migrate_test_ss_endpoint_two());
        v11.node_user_endpoint_memberships = BTreeSet::from([
            NodeUserEndpointMembership {
                user_id: "user_all".to_string(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
                endpoint_id: xp_test_fixtures::label_ss1().to_owned(),
            },
            NodeUserEndpointMembership {
                user_id: "user_all".to_string(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
                endpoint_id: xp_test_fixtures::label_ss2().to_owned(),
            },
            NodeUserEndpointMembership {
                user_id: "user_subset".to_string(),
                node_id: xp_test_fixtures::label_node1().to_owned(),
                endpoint_id: xp_test_fixtures::label_ss1().to_owned(),
            },
        ]);

        let v12 = migrate_v11_to_v12(v11).unwrap();

        assert_eq!(v12.schema_version, SCHEMA_VERSION_V12);
        assert_eq!(
            v12.user_auto_assign_endpoint_kinds.get("user_all"),
            Some(&BTreeSet::from([EndpointKind::Ss2022_2022Blake3Aes128Gcm]))
        );
        assert!(
            !v12.user_auto_assign_endpoint_kinds
                .contains_key("user_subset")
        );
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DesiredStateCommand {
    SetMeshEnabled {
        enabled: bool,
    },
    UpsertNode {
        node: Node,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        join_session: Option<JoinSession>,
    },
    DeleteNode {
        node_id: String,
        #[serde(default, skip_serializing_if = "is_false")]
        delete_endpoints: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        expected_endpoint_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        join_session: Option<JoinSession>,
    },
    BeginMembershipOperation {
        operation: Box<MembershipOperation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<Node>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        join_session: Option<JoinSession>,
    },
    TransitionMembershipOperation {
        operation: MembershipOperation,
    },
    PruneMembershipOperations {
        terminal_before: String,
    },
    UpsertEndpoint {
        endpoint: Endpoint,
        /// Optional compare-and-swap guard used by current nodes for admin PATCH.
        ///
        /// This remains an additive field on the existing command so older nodes
        /// deserialize it as the historical unconditional upsert during a rolling
        /// upgrade instead of rejecting a replicated command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<Endpoint>,
    },
    DeleteEndpoint {
        endpoint_id: String,
    },
    CreateServiceMonitor {
        monitor: ServiceMonitor,
    },
    UpdateServiceMonitor {
        monitor: ServiceMonitor,
        expected_revision: u64,
    },
    SetServiceMonitorLifecycle {
        monitor_id: String,
        lifecycle: MonitorLifecycle,
        expected_revision: u64,
        #[serde(default)]
        revision_effective_at_unix_seconds: u64,
    },
    DeleteServiceMonitor {
        monitor_id: String,
        expected_revision: u64,
    },
    CreateRealityDomain {
        domain: RealityDomain,
    },
    PatchRealityDomain {
        domain_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        disabled_node_ids: Option<BTreeSet<String>>,
    },
    DeleteRealityDomain {
        domain_id: String,
    },
    ReorderRealityDomains {
        domain_ids: Vec<String>,
    },
    UpsertUser {
        user: User,
    },
    DeleteUser {
        user_id: String,
    },
    ResetUserSubscriptionToken {
        user_id: String,
        subscription_token: String,
    },
    SetUserNodeQuota {
        user_id: String,
        node_id: String,
        quota_limit_bytes: u64,
        #[serde(default)]
        quota_reset_source: QuotaResetSource,
    },
    SetUserNodeWeight {
        user_id: String,
        node_id: String,
        weight: u16,
    },
    SetUserGlobalWeight {
        user_id: String,
        weight: u16,
    },
    SetNodeWeightPolicy {
        node_id: String,
        inherit_global: bool,
    },
    SetUserMihomoProfile {
        user_id: String,
        profile: UserMihomoProfile,
    },
    SetMihomoDeliveryMode {
        mode: MihomoDeliveryMode,
    },
    SetMihomoResourceAllowPrivateTargets {
        allow: bool,
    },
    SetGeoDbUpdateSettings {
        settings: GeoDbUpdateSettingsCompat,
    },
    /// Replace the user's access set (membership-only hard cut).
    ReplaceUserAccess {
        user_id: String,
        endpoint_ids: Vec<String>,
    },
    /// Ensure an access membership exists (idempotent; internal use).
    EnsureMembership {
        user_id: String,
        endpoint_id: String,
    },
    /// Bump `user.credential_epoch` to rotate derived credentials.
    BumpUserCredentialEpoch {
        user_id: String,
    },
    /// Legacy/WAL compatibility no-op.
    CompatNoop {
        note: String,
    },
    AppendEndpointProbeSamples {
        hour: String,
        from_node_id: String,
        samples: Vec<EndpointProbeAppendSample>,
    },
    ReplaceRepositoryMembership {
        membership: RepositoryMembership,
    },
    UpdateRepositoryMemberRuntime(RepositoryMemberRuntimePatch),
    SetResourcePolicy {
        policy: ResourcePolicy,
        expected_revision: u64,
    },
    SetReverseMeshEpoch {
        epoch: u64,
    },
    UpsertReverseMeshAssignment {
        assignment: ReverseMeshAssignment,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_generation: Option<u64>,
    },
    DeleteReverseMeshAssignment {
        target_node_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_generation: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum GrantEnabledSourceCompat {
    #[default]
    Manual,
    Quota,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct LegacyGrantCompat {
    #[serde(default)]
    grant_id: String,
    user_id: String,
    endpoint_id: String,
    #[serde(default)]
    enabled: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct UserAccessItemCompat {
    endpoint_id: String,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DesiredStateCommandCompat {
    SetMeshEnabled {
        enabled: bool,
    },
    UpsertNode {
        node: Node,
        #[serde(default)]
        join_session: Option<JoinSession>,
    },
    DeleteNode {
        node_id: String,
        #[serde(default)]
        delete_endpoints: bool,
        #[serde(default)]
        expected_endpoint_ids: Vec<String>,
        #[serde(default)]
        join_session: Option<JoinSession>,
    },
    BeginMembershipOperation {
        operation: Box<MembershipOperation>,
        #[serde(default)]
        node: Option<Node>,
        #[serde(default)]
        join_session: Option<JoinSession>,
    },
    TransitionMembershipOperation {
        operation: MembershipOperation,
    },
    PruneMembershipOperations {
        terminal_before: String,
    },
    UpsertEndpoint {
        endpoint: Endpoint,
        #[serde(default)]
        expected: Option<Endpoint>,
    },
    DeleteEndpoint {
        endpoint_id: String,
    },
    CreateServiceMonitor {
        monitor: ServiceMonitor,
    },
    UpdateServiceMonitor {
        monitor: ServiceMonitor,
        expected_revision: u64,
    },
    SetServiceMonitorLifecycle {
        monitor_id: String,
        lifecycle: MonitorLifecycle,
        expected_revision: u64,
        #[serde(default)]
        revision_effective_at_unix_seconds: u64,
    },
    DeleteServiceMonitor {
        monitor_id: String,
        expected_revision: u64,
    },
    CreateRealityDomain {
        domain: RealityDomain,
    },
    PatchRealityDomain {
        domain_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        disabled_node_ids: Option<BTreeSet<String>>,
    },
    DeleteRealityDomain {
        domain_id: String,
    },
    ReorderRealityDomains {
        domain_ids: Vec<String>,
    },
    UpsertUser {
        user: User,
    },
    DeleteUser {
        user_id: String,
    },
    ResetUserSubscriptionToken {
        user_id: String,
        subscription_token: String,
    },
    SetUserNodeQuota {
        user_id: String,
        node_id: String,
        quota_limit_bytes: u64,
        #[serde(default)]
        quota_reset_source: QuotaResetSource,
    },
    SetUserNodeWeight {
        user_id: String,
        node_id: String,
        weight: u16,
    },
    SetUserGlobalWeight {
        user_id: String,
        weight: u16,
    },
    SetNodeWeightPolicy {
        node_id: String,
        inherit_global: bool,
    },
    SetUserMihomoProfile {
        user_id: String,
        profile: UserMihomoProfile,
    },
    SetMihomoDeliveryMode {
        mode: MihomoDeliveryMode,
    },
    SetMihomoResourceAllowPrivateTargets {
        allow: bool,
    },
    SetGeoDbUpdateSettings {
        settings: GeoDbUpdateSettingsCompat,
    },
    ReplaceUserAccess {
        user_id: String,
        #[serde(default)]
        endpoint_ids: Vec<String>,
        #[serde(default)]
        items: Vec<UserAccessItemCompat>,
    },
    EnsureMembership {
        user_id: String,
        endpoint_id: String,
    },
    BumpUserCredentialEpoch {
        user_id: String,
    },
    CompatNoop {
        note: String,
    },
    AppendEndpointProbeSamples {
        hour: String,
        from_node_id: String,
        samples: Vec<EndpointProbeAppendSample>,
    },
    ReplaceRepositoryMembership {
        membership: RepositoryMembership,
    },
    UpdateRepositoryMemberRuntime(RepositoryMemberRuntimePatch),
    SetResourcePolicy {
        policy: ResourcePolicy,
        expected_revision: u64,
    },
    SetReverseMeshEpoch {
        epoch: u64,
    },
    UpsertReverseMeshAssignment {
        assignment: ReverseMeshAssignment,
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    DeleteReverseMeshAssignment {
        target_node_id: String,
        #[serde(default)]
        expected_generation: Option<u64>,
    },
    ReplaceUserGrants {
        user_id: String,
        grants: Vec<LegacyGrantCompat>,
    },
    UpsertGrant {
        grant: LegacyGrantCompat,
    },
    DeleteGrant {
        grant_id: String,
    },
    SetGrantEnabled {
        grant_id: String,
        enabled: bool,
        #[serde(default)]
        source: GrantEnabledSourceCompat,
    },
}

impl<'de> Deserialize<'de> for DesiredStateCommand {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let compat = DesiredStateCommandCompat::deserialize(deserializer)?;
        Ok(compat.into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DesiredStateApplyResult {
    Applied,
    MembershipOperation {
        operation: MembershipOperation,
    },
    NodeDeleted {
        deleted: bool,
        deleted_endpoint_tags: Vec<String>,
    },
    EndpointDeleted {
        deleted: bool,
    },
    ServiceMonitorDeleted {
        deleted: bool,
    },
    UserDeleted {
        deleted: bool,
    },
    UserTokenReset {
        applied: bool,
    },
    UserNodeQuotaSet {
        quota: UserNodeQuota,
    },
    UserAccessReplaced {
        created: usize,
        deleted: usize,
    },
    UserCredentialEpochBumped {
        user_id: String,
        credential_epoch: u32,
    },
}

fn validate_user_quota_reset(reset: &UserQuotaReset) -> Result<(), DomainError> {
    match reset {
        UserQuotaReset::Unlimited { tz_offset_minutes } => {
            validate_tz_offset_minutes(*tz_offset_minutes)?;
        }
        UserQuotaReset::Monthly {
            day_of_month,
            tz_offset_minutes,
        } => {
            validate_cycle_day_of_month(*day_of_month)?;
            validate_tz_offset_minutes(*tz_offset_minutes)?;
        }
    }
    Ok(())
}

pub(super) fn validate_node_quota_reset(reset: &NodeQuotaReset) -> Result<(), DomainError> {
    match reset {
        NodeQuotaReset::Unlimited { tz_offset_minutes } => {
            if let Some(tz_offset_minutes) = tz_offset_minutes {
                validate_tz_offset_minutes(*tz_offset_minutes)?;
            }
        }
        NodeQuotaReset::Monthly {
            day_of_month,
            tz_offset_minutes,
        } => {
            validate_cycle_day_of_month(*day_of_month)?;
            if let Some(tz_offset_minutes) = tz_offset_minutes {
                validate_tz_offset_minutes(*tz_offset_minutes)?;
            }
        }
    }
    Ok(())
}

pub(super) fn validate_node_quota_config(node: &Node) -> Result<(), DomainError> {
    // Shared node quota enforcement requires a finite cycle window.
    if node.quota_limit_bytes > 0 && matches!(node.quota_reset, NodeQuotaReset::Unlimited { .. }) {
        return Err(DomainError::InvalidNodeQuotaConfig {
            reason: "quota_limit_bytes > 0 requires quota_reset policy monthly".to_string(),
        });
    }
    Ok(())
}

fn normalize_reality_server_names(input: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::<String>::new();
    for raw in input {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Domain names are case-insensitive; dedupe by a canonical lowercase key.
        let key = trimmed.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

fn derive_global_reality_server_names(domains: &[RealityDomain], node_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::<String>::new();
    for domain in domains.iter() {
        if domain.disabled_node_ids.contains(node_id) {
            continue;
        }
        let trimmed = domain.server_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

fn build_global_vless_meta_updates(
    endpoints: &BTreeMap<String, Endpoint>,
    domains: &[RealityDomain],
) -> Result<BTreeMap<String, serde_json::Value>, StoreError> {
    let mut out = BTreeMap::<String, serde_json::Value>::new();
    for (endpoint_id, endpoint) in endpoints.iter() {
        if endpoint.kind != EndpointKind::VlessRealityVisionTcp {
            continue;
        }
        let had_mihomo_smux = endpoint.meta.get("mihomo_smux").is_some();
        let mut meta: VlessRealityVisionTcpEndpointMeta =
            serde_json::from_value(endpoint.meta.clone())?;
        if meta.reality.server_names_source != RealityServerNamesSource::Global {
            continue;
        }

        let derived = derive_global_reality_server_names(domains, &endpoint.node_id);
        if derived.is_empty() {
            return Err(DomainError::RealityDomainsWouldBreakEndpoint {
                endpoint_id: endpoint_id.clone(),
                node_id: endpoint.node_id.clone(),
            }
            .into());
        }

        meta.reality.server_names = derived;
        if !meta.managed_default {
            meta.reality.dest = format!("{}:443", meta.reality.server_names[0].trim());
        }
        out.insert(
            endpoint_id.clone(),
            serialize_vless_meta_preserving_smux(meta, had_mihomo_smux)?,
        );
    }
    Ok(out)
}

fn serialize_vless_meta_preserving_smux(
    meta: VlessRealityVisionTcpEndpointMeta,
    had_mihomo_smux: bool,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(meta)?;
    if !had_mihomo_smux {
        value
            .as_object_mut()
            .expect("serialized VLESS metadata is an object")
            .remove("mihomo_smux");
    }
    Ok(value)
}

fn apply_vless_meta_updates(
    endpoints: &mut BTreeMap<String, Endpoint>,
    updates: BTreeMap<String, serde_json::Value>,
) -> Result<(), StoreError> {
    for (endpoint_id, meta) in updates.into_iter() {
        if let Some(endpoint) = endpoints.get_mut(&endpoint_id) {
            endpoint.meta = meta;
        }
    }
    Ok(())
}

impl DesiredStateCommand {
    pub fn apply(&self, state: &mut PersistedState) -> Result<DesiredStateApplyResult, StoreError> {
        if let Some(result) = membership_operation::apply_command(state, self) {
            return result;
        }
        match self {
            Self::SetMeshEnabled { enabled } => apply_mesh_enabled(state, enabled),
            Self::BeginMembershipOperation { .. }
            | Self::TransitionMembershipOperation { .. }
            | Self::PruneMembershipOperations { .. } => {
                unreachable!("membership operation command was not handled")
            }
            Self::UpsertNode { node, join_session } => {
                crate::state_join_command::apply_upsert_node(state, node, join_session.as_ref())
            }
            Self::DeleteNode {
                node_id,
                delete_endpoints,
                expected_endpoint_ids,
                join_session,
            } => {
                crate::state_join_command::validate_session(state, join_session.as_ref())?;
                if !state.nodes.contains_key(node_id) {
                    crate::state_join_command::commit_session(state, join_session.as_ref());
                    return Ok(DesiredStateApplyResult::NodeDeleted {
                        deleted: false,
                        deleted_endpoint_tags: Vec::new(),
                    });
                }

                let endpoint_refs = state
                    .endpoints
                    .values()
                    .filter(|endpoint| endpoint.node_id == *node_id)
                    .map(|endpoint| (endpoint.endpoint_id.clone(), endpoint.tag.clone()))
                    .collect::<Vec<_>>();

                if !endpoint_refs.is_empty() && !delete_endpoints {
                    return Err(crate::domain::DomainError::NodeInUse {
                        node_id: node_id.clone(),
                        endpoint_id: endpoint_refs[0].0.clone(),
                    }
                    .into());
                }

                if *delete_endpoints {
                    let actual_endpoint_ids = endpoint_refs
                        .iter()
                        .map(|(endpoint_id, _tag)| endpoint_id.clone())
                        .collect::<BTreeSet<_>>();
                    let expected_endpoint_ids = expected_endpoint_ids
                        .iter()
                        .cloned()
                        .collect::<BTreeSet<_>>();
                    if actual_endpoint_ids != expected_endpoint_ids {
                        return Err(crate::domain::DomainError::NodeEndpointSetChanged {
                            node_id: node_id.clone(),
                        }
                        .into());
                    }
                }

                for (endpoint_id, _tag) in &endpoint_refs {
                    state.endpoints.remove(endpoint_id);
                    state.endpoint_probe_history.remove(endpoint_id);
                }

                state.nodes.remove(node_id);
                crate::state_join_command::commit_session(state, join_session.as_ref());
                for domain in state.reality_domains.iter_mut() {
                    domain.disabled_node_ids.remove(node_id);
                }

                // A node-scoped quota config becomes meaningless once the node is removed.
                for (_user_id, nodes) in state.user_node_quotas.iter_mut() {
                    nodes.remove(node_id);
                }
                state
                    .user_node_quotas
                    .retain(|_user_id, nodes| !nodes.is_empty());

                // A node-scoped weight config becomes meaningless once the node is removed.
                for (_user_id, nodes) in state.user_node_weights.iter_mut() {
                    nodes.remove(node_id);
                }
                state
                    .user_node_weights
                    .retain(|_user_id, nodes| !nodes.is_empty());
                state.node_weight_policies.remove(node_id);
                if let Some(value) = state.resource_policy.as_mut()
                    && let Ok(mut policy) = serde_json::from_value::<ResourcePolicy>(value.clone())
                    && policy.node_overrides.remove(node_id).is_some()
                {
                    *value = serde_json::to_value(policy)?;
                }

                // Cleanup endpoint probe samples and participation for the removed node.
                for (_endpoint_id, history) in state.endpoint_probe_history.iter_mut() {
                    for (_hour, bucket) in history.hours.iter_mut() {
                        bucket.by_node.remove(node_id);
                    }
                    history
                        .hours
                        .retain(|_hour, bucket| !bucket.by_node.is_empty());
                }
                state
                    .endpoint_probe_history
                    .retain(|_endpoint_id, history| !history.hours.is_empty());
                for participants in state.endpoint_probe_participants_by_hour.values_mut() {
                    participants.remove(node_id);
                }
                state
                    .endpoint_probe_participants_by_hour
                    .retain(|_hour, participants| !participants.is_empty());
                state.node_egress_probes.remove(node_id);
                capability_reports::remove_node_capability_report(state, node_id);
                state
                    .reverse_mesh_assignments
                    .retain(|target_id, assignment| {
                        target_id != node_id
                            && assignment.target_node_id != *node_id
                            && !assignment.contains_rendezvous(node_id)
                    });

                sync_node_user_endpoint_memberships(state);
                Ok(DesiredStateApplyResult::NodeDeleted {
                    deleted: true,
                    deleted_endpoint_tags: endpoint_refs
                        .into_iter()
                        .map(|(_endpoint_id, tag)| tag)
                        .collect(),
                })
            }
            Self::UpsertEndpoint { endpoint, expected } => {
                let current = state.endpoints.get(&endpoint.endpoint_id).cloned();
                membership_operation::ensure_endpoint_mutation_is_allowed(
                    state,
                    current.as_ref(),
                    Some(endpoint),
                )?;
                if let Some(expected) = expected
                    && state.endpoints.get(&endpoint.endpoint_id) != Some(expected)
                {
                    return Err(DomainError::EndpointChanged {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    }
                    .into());
                }
                validate_port(endpoint.port)?;

                if let Some((start, end)) = crate::domain::endpoint_udp_span(endpoint) {
                    for other in state.endpoints.values() {
                        if other.endpoint_id == endpoint.endpoint_id
                            || other.node_id != endpoint.node_id
                        {
                            continue;
                        }
                        if let Some((other_start, other_end)) =
                            crate::domain::endpoint_udp_span(other)
                            && start <= other_end
                            && other_start <= end
                        {
                            return Err(DomainError::EndpointPortConflict {
                                node_id: endpoint.node_id.clone(),
                                port: start,
                            }
                            .into());
                        }
                    }
                }

                let mut endpoint = endpoint.clone();
                if endpoint.kind == EndpointKind::VlessRealityVisionTcp {
                    let ingress_owner = endpoint.meta.get("ingress_owner").cloned();
                    let had_mihomo_smux = endpoint.meta.get("mihomo_smux").is_some();
                    let mut meta: VlessRealityVisionTcpEndpointMeta =
                        serde_json::from_value(endpoint.meta.clone())?;

                    let server_names = match meta.reality.server_names_source {
                        RealityServerNamesSource::Manual => {
                            let normalized =
                                normalize_reality_server_names(&meta.reality.server_names);
                            if normalized.is_empty() {
                                return Err(DomainError::VlessRealityServerNamesEmpty {
                                    endpoint_id: endpoint.endpoint_id.clone(),
                                }
                                .into());
                            }
                            for name in normalized.iter() {
                                validate_reality_server_name(name).map_err(|reason| {
                                    DomainError::InvalidRealityServerName {
                                        server_name: name.clone(),
                                        reason: reason.to_string(),
                                    }
                                })?;
                            }
                            normalized
                        }
                        RealityServerNamesSource::Global => {
                            let derived = derive_global_reality_server_names(
                                &state.reality_domains,
                                &endpoint.node_id,
                            );
                            if derived.is_empty() {
                                return Err(DomainError::RealityDomainsWouldBreakEndpoint {
                                    endpoint_id: endpoint.endpoint_id.clone(),
                                    node_id: endpoint.node_id.clone(),
                                }
                                .into());
                            }
                            for name in derived.iter() {
                                validate_reality_server_name(name).map_err(|reason| {
                                    DomainError::InvalidRealityServerName {
                                        server_name: name.clone(),
                                        reason: reason.to_string(),
                                    }
                                })?;
                            }
                            derived
                        }
                    };

                    meta.reality.server_names = server_names;
                    if meta.reality.server_names_source == RealityServerNamesSource::Global {
                        if !meta.managed_default {
                            meta.reality.dest =
                                format!("{}:443", meta.reality.server_names[0].trim());
                        }
                    } else {
                        validate_reality_dest(&meta.reality.dest).map_err(|reason| {
                            DomainError::InvalidRealityServerName {
                                server_name: meta.reality.dest.clone(),
                                reason: reason.to_string(),
                            }
                        })?;
                    }
                    if let Some(upstream) = meta.canary_upstream.as_ref() {
                        validate_canary_upstream(upstream).map_err(|reason| {
                            DomainError::InvalidRealityServerName {
                                server_name: upstream.url.clone(),
                                reason: reason.to_string(),
                            }
                        })?;
                    }
                    meta.accepted_authorities =
                        normalize_accepted_authorities(&meta.accepted_authorities).map_err(
                            |(reason, authority)| DomainError::InvalidAcceptedAuthority {
                                authority,
                                reason: reason.to_string(),
                            },
                        )?;
                    if !meta.managed_default && !meta.accepted_authorities.is_empty() {
                        return Err(DomainError::InvalidAcceptedAuthority {
                            authority: meta.accepted_authorities[0].clone(),
                            reason:
                                "accepted_authorities is only supported for managed VLESS endpoints"
                                    .to_string(),
                        }
                        .into());
                    }
                    endpoint.meta = serialize_vless_meta_preserving_smux(meta, had_mihomo_smux)?;
                    if let Some(ingress_owner) = ingress_owner {
                        endpoint.meta["ingress_owner"] = ingress_owner;
                    }
                }

                // A re-created endpoint id is a new visible object; keeping the deletion
                // record would hide its history subjects forever.
                state.deleted_endpoints.remove(&endpoint.endpoint_id);
                state
                    .endpoints
                    .insert(endpoint.endpoint_id.clone(), endpoint);
                sync_node_user_endpoint_memberships(state);
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetReverseMeshEpoch { epoch } => {
                if *epoch < state.reverse_mesh_epoch {
                    return Err(StoreError::Migration {
                        message: format!(
                            "reverse mesh epoch cannot move backwards: current={}, requested={epoch}",
                            state.reverse_mesh_epoch
                        ),
                    });
                }
                state.reverse_mesh_epoch = *epoch;
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::UpsertReverseMeshAssignment {
                assignment,
                expected_generation,
            } => {
                if !assignment.is_valid()
                    || assignment.generation == 0
                    || assignment.membership_revision == 0
                {
                    return Err(StoreError::Migration {
                        message: "invalid reverse mesh assignment".to_string(),
                    });
                }
                if !state.nodes.contains_key(&assignment.target_node_id)
                    || !state.nodes.contains_key(&assignment.primary_node_id)
                    || assignment.target_node_id == assignment.primary_node_id
                    || assignment.standby_node_id.as_ref().is_some_and(|standby| {
                        !state.nodes.contains_key(standby)
                            || standby == &assignment.target_node_id
                            || standby == &assignment.primary_node_id
                    })
                {
                    return Err(StoreError::Migration {
                        message: "reverse mesh assignment references an invalid cluster node"
                            .to_string(),
                    });
                }
                if assignment.credential_epoch != state.reverse_mesh_epoch {
                    return Err(StoreError::Migration {
                        message: format!(
                            "reverse mesh assignment credential epoch {} does not match state epoch {}",
                            assignment.credential_epoch, state.reverse_mesh_epoch
                        ),
                    });
                }
                let current = state
                    .reverse_mesh_assignments
                    .get(&assignment.target_node_id);
                let generation_floor = state
                    .reverse_mesh_generation_counters
                    .get(&assignment.target_node_id)
                    .copied()
                    .unwrap_or_default();
                if reverse_assignment::generation_cas_is_stale_replay_with_assignment(
                    current,
                    expected_generation,
                    assignment,
                    generation_floor,
                )? {
                    return Ok(DesiredStateApplyResult::Applied);
                }
                let is_same_current_generation =
                    current.is_some_and(|current| current.generation == assignment.generation);
                if assignment.generation < generation_floor
                    || (!is_same_current_generation && assignment.generation <= generation_floor)
                {
                    return Err(StoreError::Migration {
                        message: format!(
                            "reverse mesh assignment generation {} is below durable floor {}",
                            assignment.generation, generation_floor
                        ),
                    });
                }
                state
                    .reverse_mesh_assignments
                    .insert(assignment.target_node_id.clone(), assignment.clone());
                state
                    .reverse_mesh_generation_counters
                    .entry(assignment.target_node_id.clone())
                    .and_modify(|generation| *generation = (*generation).max(assignment.generation))
                    .or_insert(assignment.generation);
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::DeleteReverseMeshAssignment {
                target_node_id,
                expected_generation,
            } => {
                let current = state.reverse_mesh_assignments.get(target_node_id);
                if reverse_assignment::deletion_cas_is_stale_replay(
                    current.map(|item| item.generation),
                    expected_generation,
                    state
                        .reverse_mesh_generation_counters
                        .get(target_node_id)
                        .copied()
                        .unwrap_or_default(),
                )? {
                    return Ok(DesiredStateApplyResult::Applied);
                }
                state.reverse_mesh_assignments.remove(target_node_id);
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::DeleteEndpoint { endpoint_id } => {
                let current = state.endpoints.get(endpoint_id).cloned();
                membership_operation::ensure_endpoint_mutation_is_allowed(
                    state,
                    current.as_ref(),
                    None,
                )?;
                let deleted = state.endpoints.remove(endpoint_id).is_some();
                if let Some(current) = current.as_ref().filter(|_| deleted) {
                    record_deleted_endpoint(
                        &mut state.deleted_endpoints,
                        endpoint_id,
                        &current.node_id,
                    );
                }
                state.endpoint_probe_history.remove(endpoint_id);
                sync_node_user_endpoint_memberships(state);
                Ok(DesiredStateApplyResult::EndpointDeleted { deleted })
            }
            Self::CreateServiceMonitor { monitor } => {
                monitor
                    .validate()
                    .map_err(|error| DomainError::InvalidServiceMonitor {
                        reason: error.to_string(),
                    })?;
                if state.service_monitors.contains_key(&monitor.monitor_id) {
                    return Err(DomainError::ServiceMonitorExists {
                        monitor_id: monitor.monitor_id.clone(),
                    }
                    .into());
                }
                state
                    .service_monitors
                    .insert(monitor.monitor_id.clone(), monitor.clone());
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::UpdateServiceMonitor {
                monitor,
                expected_revision,
            } => {
                monitor
                    .validate()
                    .map_err(|error| DomainError::InvalidServiceMonitor {
                        reason: error.to_string(),
                    })?;
                let current = state
                    .service_monitors
                    .get(&monitor.monitor_id)
                    .ok_or_else(|| DomainError::MissingServiceMonitor {
                        monitor_id: monitor.monitor_id.clone(),
                    })?;
                if current.revision != *expected_revision
                    || monitor.revision != current.revision.saturating_add(1)
                {
                    return Err(DomainError::ServiceMonitorChanged {
                        monitor_id: monitor.monitor_id.clone(),
                    }
                    .into());
                }
                state
                    .service_monitors
                    .insert(monitor.monitor_id.clone(), monitor.clone());
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetServiceMonitorLifecycle {
                monitor_id,
                lifecycle,
                expected_revision,
                revision_effective_at_unix_seconds,
            } => {
                let monitor = state.service_monitors.get_mut(monitor_id).ok_or_else(|| {
                    DomainError::MissingServiceMonitor {
                        monitor_id: monitor_id.clone(),
                    }
                })?;
                if monitor.revision != *expected_revision {
                    return Err(DomainError::ServiceMonitorChanged {
                        monitor_id: monitor_id.clone(),
                    }
                    .into());
                }
                monitor.lifecycle = lifecycle.clone();
                monitor.revision = monitor.revision.saturating_add(1);
                if *revision_effective_at_unix_seconds > 0 {
                    monitor.revision_effective_at_unix_seconds =
                        *revision_effective_at_unix_seconds;
                }
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::DeleteServiceMonitor {
                monitor_id,
                expected_revision,
            } => {
                let Some(monitor) = state.service_monitors.get(monitor_id) else {
                    return Ok(DesiredStateApplyResult::ServiceMonitorDeleted { deleted: false });
                };
                if monitor.revision != *expected_revision {
                    return Err(DomainError::ServiceMonitorChanged {
                        monitor_id: monitor_id.clone(),
                    }
                    .into());
                }
                let mut deleted_monitor = monitor.clone();
                deleted_monitor.lifecycle = MonitorLifecycle::Deleted;
                deleted_monitor.revision = deleted_monitor.revision.saturating_add(1);
                state
                    .service_monitors
                    .insert(monitor_id.clone(), deleted_monitor);
                Ok(DesiredStateApplyResult::ServiceMonitorDeleted { deleted: true })
            }
            Self::CreateRealityDomain { domain } => {
                let mut domain = domain.clone();
                domain.server_name = domain.server_name.trim().to_string();
                if let Err(reason) = validate_reality_server_name(domain.server_name.as_str()) {
                    return Err(DomainError::InvalidRealityServerName {
                        server_name: domain.server_name,
                        reason: reason.to_string(),
                    }
                    .into());
                }

                // Uniqueness (case-insensitive).
                let key = domain.server_name.to_ascii_lowercase();
                if state
                    .reality_domains
                    .iter()
                    .any(|d| d.server_name.to_ascii_lowercase() == key)
                {
                    return Err(DomainError::RealityDomainNameConflict {
                        server_name: domain.server_name,
                    }
                    .into());
                }

                // Node IDs must exist.
                for node_id in domain.disabled_node_ids.iter() {
                    if !state.nodes.contains_key(node_id) {
                        return Err(DomainError::MissingNode {
                            node_id: node_id.clone(),
                        }
                        .into());
                    }
                }

                let mut next_domains = state.reality_domains.clone();
                next_domains.push(domain);
                let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;

                state.reality_domains = next_domains;
                apply_vless_meta_updates(&mut state.endpoints, updates)?;

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::PatchRealityDomain {
                domain_id,
                server_name,
                disabled_node_ids,
            } => {
                let Some(existing_idx) = state
                    .reality_domains
                    .iter()
                    .position(|d| d.domain_id == *domain_id)
                else {
                    return Err(DomainError::RealityDomainNotFound {
                        domain_id: domain_id.clone(),
                    }
                    .into());
                };

                let mut next_domains = state.reality_domains.clone();
                let mut next = next_domains
                    .get(existing_idx)
                    .cloned()
                    .expect("index checked above");

                if let Some(server_name) = server_name.as_ref() {
                    let trimmed = server_name.trim();
                    if let Err(reason) = validate_reality_server_name(trimmed) {
                        return Err(DomainError::InvalidRealityServerName {
                            server_name: trimmed.to_string(),
                            reason: reason.to_string(),
                        }
                        .into());
                    }

                    let key = trimmed.to_ascii_lowercase();
                    if next_domains.iter().any(|d| {
                        d.domain_id != next.domain_id && d.server_name.to_ascii_lowercase() == key
                    }) {
                        return Err(DomainError::RealityDomainNameConflict {
                            server_name: trimmed.to_string(),
                        }
                        .into());
                    }

                    next.server_name = trimmed.to_string();
                }

                if let Some(disabled) = disabled_node_ids.as_ref() {
                    for node_id in disabled.iter() {
                        if !state.nodes.contains_key(node_id) {
                            return Err(DomainError::MissingNode {
                                node_id: node_id.clone(),
                            }
                            .into());
                        }
                    }
                    next.disabled_node_ids = disabled.clone();
                }

                next_domains[existing_idx] = next;
                let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;

                state.reality_domains = next_domains;
                apply_vless_meta_updates(&mut state.endpoints, updates)?;

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::DeleteRealityDomain { domain_id } => {
                if !state
                    .reality_domains
                    .iter()
                    .any(|d| d.domain_id == *domain_id)
                {
                    return Err(DomainError::RealityDomainNotFound {
                        domain_id: domain_id.clone(),
                    }
                    .into());
                }

                let mut next_domains: Vec<RealityDomain> = state
                    .reality_domains
                    .iter()
                    .filter(|d| d.domain_id != *domain_id)
                    .cloned()
                    .collect();

                // Ensure we do not end up with duplicate IDs (should be impossible) and keep
                // deterministic seed behavior.
                if next_domains.len() == state.reality_domains.len() {
                    return Err(DomainError::RealityDomainNotFound {
                        domain_id: domain_id.clone(),
                    }
                    .into());
                }

                let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;

                state.reality_domains = std::mem::take(&mut next_domains);
                apply_vless_meta_updates(&mut state.endpoints, updates)?;

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::ReorderRealityDomains { domain_ids } => {
                if domain_ids.len() != state.reality_domains.len() {
                    return Err(DomainError::RealityDomainsReorderInvalid {
                        reason: format!(
                            "length mismatch: expected {} got {}",
                            state.reality_domains.len(),
                            domain_ids.len()
                        ),
                    }
                    .into());
                }

                let mut seen = BTreeSet::new();
                for id in domain_ids.iter() {
                    if !seen.insert(id.clone()) {
                        return Err(DomainError::RealityDomainsReorderInvalid {
                            reason: format!("duplicate domain_id: {id}"),
                        }
                        .into());
                    }
                }

                let mut by_id = std::collections::BTreeMap::<String, RealityDomain>::new();
                for d in state.reality_domains.iter() {
                    by_id.insert(d.domain_id.clone(), d.clone());
                }

                let mut next_domains = Vec::with_capacity(domain_ids.len());
                for id in domain_ids.iter() {
                    let Some(domain) = by_id.remove(id) else {
                        return Err(DomainError::RealityDomainsReorderInvalid {
                            reason: format!("unknown domain_id: {id}"),
                        }
                        .into());
                    };
                    next_domains.push(domain);
                }

                if !by_id.is_empty() {
                    return Err(DomainError::RealityDomainsReorderInvalid {
                        reason: "missing some domain_ids in reorder payload".to_string(),
                    }
                    .into());
                }

                let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;
                state.reality_domains = next_domains;
                apply_vless_meta_updates(&mut state.endpoints, updates)?;

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::UpsertUser { user } => {
                validate_user_quota_reset(&user.quota_reset)?;
                state.users.insert(user.user_id.clone(), user.clone());
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::DeleteUser { user_id } => {
                state.mihomo_resource_revision = state.mihomo_resource_revision.wrapping_add(1);
                let deleted = state.users.remove(user_id).is_some();
                state.user_node_quotas.remove(user_id);
                state.user_node_weights.remove(user_id);
                state.user_global_weights.remove(user_id);
                state.user_mihomo_profiles.remove(user_id);
                sync_node_user_endpoint_memberships(state);
                Ok(DesiredStateApplyResult::UserDeleted { deleted })
            }
            Self::ResetUserSubscriptionToken {
                user_id,
                subscription_token,
            } => {
                let user = match state.users.get_mut(user_id) {
                    Some(user) => user,
                    None => return Ok(DesiredStateApplyResult::UserTokenReset { applied: false }),
                };
                user.subscription_token = subscription_token.clone();
                Ok(DesiredStateApplyResult::UserTokenReset { applied: true })
            }
            Self::SetUserNodeQuota {
                user_id,
                node_id,
                quota_limit_bytes,
                quota_reset_source,
            } => {
                if !state.users.contains_key(user_id) {
                    return Err(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    }
                    .into());
                }
                if !state.nodes.contains_key(node_id) {
                    return Err(DomainError::MissingNode {
                        node_id: node_id.clone(),
                    }
                    .into());
                }

                state
                    .user_node_quotas
                    .entry(user_id.clone())
                    .or_default()
                    .insert(
                        node_id.clone(),
                        UserNodeQuotaConfig {
                            quota_limit_bytes: Some(*quota_limit_bytes),
                            quota_reset_source: quota_reset_source.clone(),
                        },
                    );

                Ok(DesiredStateApplyResult::UserNodeQuotaSet {
                    quota: UserNodeQuota {
                        user_id: user_id.clone(),
                        node_id: node_id.clone(),
                        quota_limit_bytes: *quota_limit_bytes,
                        quota_reset_source: quota_reset_source.clone(),
                    },
                })
            }
            Self::SetUserNodeWeight {
                user_id,
                node_id,
                weight,
            } => {
                if !state.users.contains_key(user_id) {
                    return Err(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    }
                    .into());
                }
                if !state.nodes.contains_key(node_id) {
                    return Err(DomainError::MissingNode {
                        node_id: node_id.clone(),
                    }
                    .into());
                }

                state
                    .user_node_weights
                    .entry(user_id.clone())
                    .or_default()
                    .insert(node_id.clone(), UserNodeWeightConfig { weight: *weight });
                state.node_weight_policies.insert(
                    node_id.clone(),
                    NodeWeightPolicyConfig {
                        inherit_global: false,
                    },
                );

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetUserGlobalWeight { user_id, weight } => {
                if !state.users.contains_key(user_id) {
                    return Err(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    }
                    .into());
                }

                state
                    .user_global_weights
                    .insert(user_id.clone(), UserGlobalWeightConfig { weight: *weight });

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetNodeWeightPolicy {
                node_id,
                inherit_global,
            } => {
                if !state.nodes.contains_key(node_id) {
                    return Err(DomainError::MissingNode {
                        node_id: node_id.clone(),
                    }
                    .into());
                }
                state.node_weight_policies.insert(
                    node_id.clone(),
                    NodeWeightPolicyConfig {
                        inherit_global: *inherit_global,
                    },
                );

                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetUserMihomoProfile { user_id, profile } => {
                if !state.users.contains_key(user_id) {
                    return Err(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    }
                    .into());
                }
                state.mihomo_resource_revision = state.mihomo_resource_revision.wrapping_add(1);
                state
                    .user_mihomo_profiles
                    .insert(user_id.clone(), profile.clone());
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetMihomoDeliveryMode { mode } => {
                state.mihomo_delivery_mode = *mode;
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetMihomoResourceAllowPrivateTargets { allow } => {
                state.mihomo_resource_allow_private_targets = *allow;
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetGeoDbUpdateSettings { .. } => Ok(DesiredStateApplyResult::Applied),
            Self::ReplaceUserAccess {
                user_id,
                endpoint_ids,
            } => {
                if !state.users.contains_key(user_id) {
                    return Err(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    }
                    .into());
                }

                let desired_endpoint_ids: BTreeSet<String> = endpoint_ids.iter().cloned().collect();
                for endpoint_id in desired_endpoint_ids.iter() {
                    if !state.endpoints.contains_key(endpoint_id) {
                        return Err(DomainError::MissingEndpoint {
                            endpoint_id: endpoint_id.clone(),
                        }
                        .into());
                    }
                }

                let existing_endpoint_ids: BTreeSet<String> = state
                    .node_user_endpoint_memberships
                    .iter()
                    .filter(|m| m.user_id == *user_id)
                    .map(|m| m.endpoint_id.clone())
                    .collect();

                let created = desired_endpoint_ids
                    .difference(&existing_endpoint_ids)
                    .count();
                let deleted = existing_endpoint_ids
                    .difference(&desired_endpoint_ids)
                    .count();

                // Hard-cut semantics: the resulting memberships set for the user must be exactly
                // equal to the desired endpoint list.
                state
                    .node_user_endpoint_memberships
                    .retain(|m| m.user_id != *user_id);

                for endpoint_id in desired_endpoint_ids {
                    let endpoint = state
                        .endpoints
                        .get(&endpoint_id)
                        .expect("validated endpoint exists");
                    state
                        .node_user_endpoint_memberships
                        .insert(NodeUserEndpointMembership {
                            user_id: user_id.clone(),
                            node_id: endpoint.node_id.clone(),
                            endpoint_id: endpoint.endpoint_id.clone(),
                        });
                }

                let desired_endpoint_ids: BTreeSet<String> = state
                    .node_user_endpoint_memberships
                    .iter()
                    .filter(|m| m.user_id == *user_id)
                    .map(|m| m.endpoint_id.clone())
                    .collect();
                let auto_assign_kinds =
                    infer_auto_assign_endpoint_kinds_for_user(state, &desired_endpoint_ids);
                if auto_assign_kinds.is_empty() {
                    state.user_auto_assign_endpoint_kinds.remove(user_id);
                } else {
                    state
                        .user_auto_assign_endpoint_kinds
                        .insert(user_id.clone(), auto_assign_kinds);
                }

                sync_node_user_endpoint_memberships(state);
                Ok(DesiredStateApplyResult::UserAccessReplaced { created, deleted })
            }
            Self::EnsureMembership {
                user_id,
                endpoint_id,
            } => {
                if !state.users.contains_key(user_id) {
                    return Err(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    }
                    .into());
                }
                let endpoint = state.endpoints.get(endpoint_id).ok_or_else(|| {
                    StoreError::Domain(DomainError::MissingEndpoint {
                        endpoint_id: endpoint_id.clone(),
                    })
                })?;
                state
                    .node_user_endpoint_memberships
                    .insert(NodeUserEndpointMembership {
                        user_id: user_id.clone(),
                        node_id: endpoint.node_id.clone(),
                        endpoint_id: endpoint.endpoint_id.clone(),
                    });
                sync_node_user_endpoint_memberships(state);
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::BumpUserCredentialEpoch { user_id } => {
                let user = state.users.get_mut(user_id).ok_or_else(|| {
                    StoreError::Domain(DomainError::MissingUser {
                        user_id: user_id.clone(),
                    })
                })?;
                user.credential_epoch = user.credential_epoch.saturating_add(1);
                Ok(DesiredStateApplyResult::UserCredentialEpochBumped {
                    user_id: user_id.clone(),
                    credential_epoch: user.credential_epoch,
                })
            }
            Self::CompatNoop { note } => Ok(capability_reports::apply_compat_noop(state, note)),
            Self::AppendEndpointProbeSamples {
                hour,
                from_node_id,
                samples,
            } => {
                state
                    .endpoint_probe_participants_by_hour
                    .entry(hour.clone())
                    .or_default()
                    .insert(from_node_id.clone());
                prune_endpoint_probe_hour_map(&mut state.endpoint_probe_participants_by_hour);

                for sample in samples {
                    if !state.endpoints.contains_key(&sample.endpoint_id) {
                        // Endpoints can be deleted concurrently with a probe run. Ignore samples
                        // for missing endpoints to keep probing resilient.
                        continue;
                    }

                    let history = state
                        .endpoint_probe_history
                        .entry(sample.endpoint_id.clone())
                        .or_default();
                    let bucket = history.hours.entry(hour.clone()).or_default();
                    bucket.by_node.insert(
                        from_node_id.clone(),
                        EndpointProbeNodeSample {
                            ok: sample.ok,
                            skipped: sample.skipped,
                            checked_at: sample.checked_at.clone(),
                            latency_ms: sample.latency_ms,
                            target_id: sample.target_id.clone(),
                            target_url: sample.target_url.clone(),
                            error: sample.error.clone(),
                            config_hash: sample.config_hash.clone(),
                        },
                    );
                    prune_endpoint_probe_hour_map(&mut history.hours);
                }
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::ReplaceRepositoryMembership { membership } => {
                apply_repository_membership(state, membership)?;
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::UpdateRepositoryMemberRuntime(patch) => {
                apply_repository_member_runtime_update(state, patch).map_err(|error| {
                    StoreError::Migration {
                        message: error.to_string(),
                    }
                })?;
                Ok(DesiredStateApplyResult::Applied)
            }
            Self::SetResourcePolicy {
                policy,
                expected_revision,
            } => {
                let current = state
                    .resource_policy
                    .as_ref()
                    .and_then(|value| serde_json::from_value::<ResourcePolicy>(value.clone()).ok())
                    .unwrap_or_default();
                if current.revision != *expected_revision {
                    return Err(StoreError::ResourcePolicyConflict {
                        current_revision: current.revision,
                    });
                }
                let mut committed = policy.clone();
                committed.revision = expected_revision.saturating_add(1);
                committed
                    .validate()
                    .map_err(|message| StoreError::ResourcePolicyInvalid { message })?;
                state.resource_policy = Some(serde_json::to_value(committed)?);
                Ok(DesiredStateApplyResult::Applied)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedUsage {
    pub schema_version: u32,
    #[serde(default)]
    pub memberships: BTreeMap<String, MembershipUsage>,
    /// Local-only pacing state for shared node quota enforcement.
    ///
    /// Keyed by `(user_id, node_id)`.
    #[serde(default)]
    pub user_node_pacing: BTreeMap<String, BTreeMap<String, UserNodePacing>>,
    /// Local-only pacing state keyed by `node_id`.
    #[serde(default)]
    pub node_pacing: BTreeMap<String, NodePacing>,
    /// Local-only marker: last applied credential_epoch per user on this node.
    #[serde(default)]
    pub user_credential_epochs_applied: BTreeMap<String, u32>,
    /// Local-only cache: last applied desired users per endpoint on this node.
    ///
    /// Keyed by `endpoint_id`, values are `user_id` sets (excluding quota-banned memberships).
    #[serde(default)]
    pub endpoint_users_applied: BTreeMap<String, BTreeSet<String>>,
}

impl PersistedUsage {
    pub fn empty() -> Self {
        Self {
            schema_version: USAGE_SCHEMA_VERSION,
            memberships: BTreeMap::new(),
            user_node_pacing: BTreeMap::new(),
            node_pacing: BTreeMap::new(),
            user_credential_epochs_applied: BTreeMap::new(),
            endpoint_users_applied: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserNodePacing {
    pub bank_bytes: u64,
    #[serde(default)]
    pub last_total_used_bytes: u64,
    /// Last computed base quota for this `(user,node)` in bytes.
    ///
    /// This allows the quota engine to reconcile pacing immediately when policy inputs
    /// change mid-cycle (node quota, user weights, user tiers, etc.).
    #[serde(default)]
    pub last_base_quota_bytes: u64,
    /// Last seen user priority tier for this `(user,node)`.
    #[serde(default)]
    pub last_priority_tier: UserPriorityTier,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodePacing {
    pub cycle_start_at: String,
    pub cycle_end_at: String,
    pub last_day_index: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MembershipUsage {
    pub cycle_start_at: String,
    pub cycle_end_at: String,
    pub used_bytes: u64,
    pub last_uplink_total: u64,
    pub last_downlink_total: u64,
    pub last_seen_at: String,
    #[serde(default)]
    pub quota_banned: bool,
    #[serde(default)]
    pub quota_banned_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct PersistedUsageV1Compat {
    pub schema_version: u32,
    #[serde(default)]
    pub grants: BTreeMap<String, GrantUsageV1Compat>,
    #[serde(default)]
    pub user_node_pacing: BTreeMap<String, BTreeMap<String, UserNodePacing>>,
    #[serde(default)]
    pub node_pacing: BTreeMap<String, NodePacing>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct GrantUsageV1Compat {
    pub cycle_start_at: String,
    pub cycle_end_at: String,
    pub used_bytes: u64,
    pub last_uplink_total: u64,
    pub last_downlink_total: u64,
    pub last_seen_at: String,
    #[serde(default)]
    pub quota_banned: bool,
    #[serde(default)]
    pub quota_banned_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageSnapshot {
    pub cycle_start_at: String,
    pub cycle_end_at: String,
    pub used_bytes: u64,
}

#[derive(Debug)]
pub struct JsonSnapshotStore {
    history_storage: HistoryStorage,
    state: PersistedState,
    usage: PersistedUsage,
    inbound_ip_usage: PersistedInboundIpUsage,
    tcp_connection_usage: PersistedTcpConnectionUsage,
}

impl JsonSnapshotStore {
    pub fn load_or_init(init: StoreInit) -> Result<Self, StoreError> {
        fs::create_dir_all(&init.data_dir)?;

        let history_storage = HistoryStorage::open(&init.data_dir);
        let (mut state, grant_id_to_membership_key, is_new_state, mut migrated) =
            if let Some(bytes) = read_history_snapshot(&history_storage, STATE_KEY)? {
                let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
                let schema_version = raw
                    .get("schema_version")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;

                match schema_version {
                    SCHEMA_VERSION => {
                        let current: PersistedState = serde_json::from_value(raw)?;
                        (current, None, false, false)
                    }
                    SCHEMA_VERSION_V13 => {
                        let v13: PersistedState = serde_json::from_value(raw)?;
                        (migrate_v13_to_v14(v13)?, None, false, true)
                    }
                    SCHEMA_VERSION_V12 => {
                        let v12: PersistedState = serde_json::from_value(raw)?;
                        (
                            migrate_v13_to_v14(migrate_v12_to_v13(v12)?)?,
                            None,
                            false,
                            true,
                        )
                    }
                    SCHEMA_VERSION_V11 => {
                        let v11: PersistedState = serde_json::from_value(raw)?;
                        (
                            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?,
                            None,
                            false,
                            true,
                        )
                    }
                    SCHEMA_VERSION_V10 => {
                        let v10: PersistedState = serde_json::from_value(raw)?;
                        let v11 = migrate_v10_to_v11(v10)?;
                        (
                            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?,
                            None,
                            false,
                            true,
                        )
                    }
                    SCHEMA_VERSION_V9 | SCHEMA_VERSION_V8 | SCHEMA_VERSION_V7
                    | SCHEMA_VERSION_V6 | SCHEMA_VERSION_V5 | SCHEMA_VERSION_V4 | 3 => {
                        let mut legacy: PersistedStateV9Compat = serde_json::from_value(raw)?;
                        let mut migrated = false;

                        legacy = match schema_version {
                            3 => {
                                migrated = true;
                                migrate_v3_to_v4(legacy)?
                            }
                            _ => legacy,
                        };
                        legacy = if legacy.schema_version == SCHEMA_VERSION_V4 {
                            // v4 may have empty reality domains (seeded in v5).
                            migrated = true;
                            migrate_v4_to_v5(legacy)?
                        } else {
                            legacy
                        };
                        legacy = if legacy.schema_version == SCHEMA_VERSION_V5 {
                            migrated = true;
                            migrate_v5_to_v6(legacy)?
                        } else {
                            legacy
                        };
                        legacy = if legacy.schema_version == SCHEMA_VERSION_V6 {
                            migrated = true;
                            migrate_v6_to_v7(legacy)?
                        } else {
                            legacy
                        };
                        legacy = if legacy.schema_version == SCHEMA_VERSION_V7 {
                            migrated = true;
                            migrate_v7_to_v8(legacy)?
                        } else {
                            legacy
                        };

                        let (v10, mapping, stats) = migrate_v9_compat_to_v10(legacy)?;
                        let v11 = migrate_v10_to_v11(v10)?;
                        let v12 =
                            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?;
                        // Best-effort migration stats (logs are useful in production upgrades).
                        tracing::info!(
                            grants_total = stats.grants_total,
                            grants_orphan_dropped = stats.grants_orphan_dropped,
                            memberships_created = stats.memberships_created,
                            memberships_deduped = stats.memberships_deduped,
                            user_node_quotas_cleared = stats.user_node_quotas_cleared,
                            "state migration: legacy->v10 (remove grants hard cut)"
                        );

                        let _ = migrated;
                        (v12, Some(mapping), false, true)
                    }
                    2 | 1 => {
                        let v2: PersistedStateV2Like = serde_json::from_value(raw)?;
                        let v4 = migrate_v2_like_to_v3(v2)?;
                        let v5 = migrate_v4_to_v5(v4)?;
                        let v6 = migrate_v5_to_v6(v5)?;
                        let v7 = migrate_v6_to_v7(v6)?;
                        let v8 = migrate_v7_to_v8(v7)?;

                        let (v10, mapping, stats) = migrate_v9_compat_to_v10(v8)?;
                        let v11 = migrate_v10_to_v11(v10)?;
                        let v12 =
                            migrate_v13_to_v14(migrate_v12_to_v13(migrate_v11_to_v12(v11)?)?)?;
                        tracing::info!(
                            grants_total = stats.grants_total,
                            grants_orphan_dropped = stats.grants_orphan_dropped,
                            memberships_created = stats.memberships_created,
                            memberships_deduped = stats.memberships_deduped,
                            user_node_quotas_cleared = stats.user_node_quotas_cleared,
                            "state migration: v2like->v10 (remove grants hard cut)"
                        );
                        (v12, Some(mapping), false, true)
                    }
                    got => {
                        return Err(StoreError::SchemaVersionMismatch {
                            expected: SCHEMA_VERSION,
                            got,
                        });
                    }
                }
            } else {
                let node_id = init.bootstrap_node_id.unwrap_or_else(new_ulid_string);
                let node = Node {
                    node_id: node_id.clone(),
                    node_name: init.bootstrap_node_name,
                    access_host: init.bootstrap_access_host,
                    api_base_url: init.bootstrap_api_base_url,
                    quota_limit_bytes: 0,
                    quota_reset: NodeQuotaReset::default(),
                };

                let mut state = PersistedState::empty();
                state.nodes.insert(node_id, node);
                state.reality_domains = default_seed_reality_domains();
                (state, None, true, false)
            };

        if state.schema_version != SCHEMA_VERSION {
            return Err(StoreError::SchemaVersionMismatch {
                expected: SCHEMA_VERSION,
                got: state.schema_version,
            });
        }

        // Backward-compatible cleanup: `public_domain` used to exist in VLESS endpoint meta,
        // but it's a redundant xp-only field and is not used by the system.
        for endpoint in state.endpoints.values_mut() {
            if endpoint.kind == EndpointKind::VlessRealityVisionTcp
                && let Some(meta) = endpoint.meta.as_object_mut()
                && meta.remove("public_domain").is_some()
            {
                migrated = true;
            }
        }
        if prune_deleted_nodes_from_endpoint_probe_tracking(&mut state) {
            migrated = true;
        }

        let normalized_global_weights =
            normalize_user_global_weights(&state, state.user_global_weights.clone());
        if normalized_global_weights != state.user_global_weights {
            state.user_global_weights = normalized_global_weights;
            migrated = true;
        }

        let normalized_node_policies =
            normalize_node_weight_policies(&state, state.node_weight_policies.clone());
        if normalized_node_policies != state.node_weight_policies {
            state.node_weight_policies = normalized_node_policies;
            migrated = true;
        }

        let normalized_auto_assign = normalize_user_auto_assign_endpoint_kinds(
            &state,
            state.user_auto_assign_endpoint_kinds.clone(),
        );
        if normalized_auto_assign != state.user_auto_assign_endpoint_kinds {
            state.user_auto_assign_endpoint_kinds = normalized_auto_assign;
            migrated = true;
        }

        let normalized_memberships = normalize_node_user_endpoint_memberships(
            &state,
            state.node_user_endpoint_memberships.clone(),
        );
        if normalized_memberships != state.node_user_endpoint_memberships {
            state.node_user_endpoint_memberships = normalized_memberships;
            migrated = true;
        }

        let expected_memberships = build_node_user_endpoint_memberships(&state);
        if expected_memberships != state.node_user_endpoint_memberships {
            state.node_user_endpoint_memberships = expected_memberships;
            migrated = true;
        }

        let allowed_membership_keys = state
            .node_user_endpoint_memberships
            .iter()
            .map(|m| membership_key(&m.user_id, &m.endpoint_id))
            .collect::<BTreeSet<_>>();
        let allowed_tcp_endpoints = state
            .endpoints
            .values()
            .map(|endpoint| {
                (
                    endpoint.endpoint_id.clone(),
                    TcpConnectionEndpointView {
                        node_id: endpoint.node_id.clone(),
                        endpoint_id: endpoint.endpoint_id.clone(),
                        endpoint_tag: endpoint.tag.clone(),
                        port: endpoint.port,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        let mut usage_migrated = false;
        let mut usage = if let Some(bytes) = read_history_snapshot(&history_storage, USAGE_KEY)? {
            let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
            let usage_schema_version = raw
                .get("schema_version")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;

            match usage_schema_version {
                USAGE_SCHEMA_VERSION => serde_json::from_value(raw)?,
                USAGE_SCHEMA_VERSION_V1 => {
                    match grant_id_to_membership_key.as_ref() {
                        Some(mapping) => {
                            let v1: PersistedUsageV1Compat = serde_json::from_value(raw)?;
                            let (v2, stats) =
                                migrate_usage_v1_to_v2(v1, mapping, &allowed_membership_keys);
                            tracing::info!(
                                grants_total = stats.grants_total,
                                grants_mapped = stats.grants_mapped,
                                grants_dropped_no_mapping = stats.grants_dropped_no_mapping,
                                memberships_created = stats.memberships_created,
                                memberships_dropped_not_in_state =
                                    stats.memberships_dropped_not_in_state,
                                "usage migration: v1(grants)->v2(memberships)"
                            );
                            migrated = true;
                            usage_migrated = true;
                            v2
                        }
                        None => {
                            // Recovery path: it's possible to end up with a v10 state and a v1
                            // usage file if the process crashes between saving them during an
                            // upgrade. In that case, the legacy grant mapping is no longer
                            // available, so we cannot safely migrate usage. Prefer booting with
                            // an empty v2 usage file over refusing to start.
                            tracing::warn!(
                                "usage migration: legacy grant mapping is missing; discarding v1 usage and resetting to v2 empty"
                            );
                            migrated = true;
                            usage_migrated = true;
                            PersistedUsage::empty()
                        }
                    }
                }
                got => {
                    return Err(StoreError::SchemaVersionMismatch {
                        expected: USAGE_SCHEMA_VERSION,
                        got,
                    });
                }
            }
        } else {
            PersistedUsage::empty()
        };

        // Always retain usage only for currently active memberships, even when usage is already v2.
        let before_usage = usage.memberships.len();
        usage
            .memberships
            .retain(|membership_key, _| allowed_membership_keys.contains(membership_key));
        if usage.memberships.len() != before_usage {
            migrated = true;
            usage_migrated = true;
        }

        let mut inbound_ip_usage_migrated = false;
        let mut inbound_ip_usage =
            if let Some(bytes) = read_history_snapshot(&history_storage, INBOUND_IP_USAGE_KEY)? {
                serde_json::from_slice::<PersistedInboundIpUsage>(&bytes)?
            } else {
                PersistedInboundIpUsage::default()
            };
        if inbound_ip_usage.normalize(&allowed_membership_keys) {
            inbound_ip_usage_migrated = true;
        }

        let mut tcp_connection_usage_migrated = false;
        let mut tcp_connection_usage = if let Some(bytes) =
            read_history_snapshot(&history_storage, TCP_CONNECTION_USAGE_KEY)?
        {
            serde_json::from_slice::<PersistedTcpConnectionUsage>(&bytes)?
        } else {
            PersistedTcpConnectionUsage::default()
        };
        if tcp_connection_usage.normalize(&allowed_tcp_endpoints) {
            tcp_connection_usage_migrated = true;
        }

        let store = Self {
            history_storage,
            state,
            usage,
            inbound_ip_usage,
            tcp_connection_usage,
        };

        if is_new_state || migrated {
            store.save()?;
        }
        if usage_migrated {
            store.save_usage()?;
        }
        if inbound_ip_usage_migrated {
            store.save_inbound_ip_usage()?;
        }
        if tcp_connection_usage_migrated {
            store.save_tcp_connection_usage()?;
        }

        Ok(store)
    }

    pub fn state(&self) -> &PersistedState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut PersistedState {
        self.state.mihomo_resource_revision = self.state.mihomo_resource_revision.wrapping_add(1);
        &mut self.state
    }

    pub fn endpoint_probe_participants_for_hour(&self, hour: &str) -> BTreeSet<String> {
        let mut participants = self
            .state
            .endpoint_probe_participants_by_hour
            .get(hour)
            .cloned()
            .unwrap_or_default();
        for history in self.state.endpoint_probe_history.values() {
            if let Some(bucket) = history.hours.get(hour) {
                participants.extend(bucket.by_node.keys().cloned());
            }
        }
        participants
    }

    pub fn save(&self) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec_pretty(&self.state)?;
        write_history_snapshot(&self.history_storage, STATE_KEY, &bytes)?;
        Ok(())
    }

    pub fn save_usage(&self) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec_pretty(&self.usage)?;
        write_history_snapshot(&self.history_storage, USAGE_KEY, &bytes)?;
        Ok(())
    }

    pub fn inbound_ip_usage(&self) -> &PersistedInboundIpUsage {
        &self.inbound_ip_usage
    }

    pub fn tcp_connection_usage(&self) -> &PersistedTcpConnectionUsage {
        &self.tcp_connection_usage
    }

    pub fn save_inbound_ip_usage(&self) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec_pretty(&self.inbound_ip_usage)?;
        write_history_snapshot(&self.history_storage, INBOUND_IP_USAGE_KEY, &bytes)?;
        Ok(())
    }

    pub fn save_tcp_connection_usage(&self) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec_pretty(&self.tcp_connection_usage)?;
        write_history_snapshot(&self.history_storage, TCP_CONNECTION_USAGE_KEY, &bytes)?;
        Ok(())
    }

    pub fn update_inbound_ip_usage<R>(
        &mut self,
        f: impl FnOnce(&mut PersistedInboundIpUsage) -> R,
    ) -> Result<R, StoreError> {
        let out = f(&mut self.inbound_ip_usage);
        self.save_inbound_ip_usage()?;
        Ok(out)
    }

    pub fn maybe_update_inbound_ip_usage(
        &mut self,
        f: impl FnOnce(&mut PersistedInboundIpUsage) -> bool,
    ) -> Result<bool, StoreError> {
        let changed = f(&mut self.inbound_ip_usage);
        if changed {
            self.save_inbound_ip_usage()?;
        }
        Ok(changed)
    }

    pub fn latest_inbound_ip_usage_minute(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.inbound_ip_usage.latest_minute_dt()
    }

    pub fn latest_tcp_connection_usage_minute(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.tcp_connection_usage.latest_minute_dt()
    }

    pub fn clear_membership_inbound_ip_usage(
        &mut self,
        membership_key: &str,
    ) -> Result<(), StoreError> {
        if self.inbound_ip_usage.clear_membership(membership_key) {
            self.save_inbound_ip_usage()?;
        }
        Ok(())
    }

    pub fn collect_inbound_ip_usage_lookup_candidates(
        &self,
        minute: chrono::DateTime<chrono::Utc>,
        samples: &[InboundIpMinuteSample],
    ) -> Vec<String> {
        self.inbound_ip_usage
            .collect_lookup_candidates(minute, samples)
    }

    pub fn record_inbound_ip_usage_samples(
        &mut self,
        minute: chrono::DateTime<chrono::Utc>,
        online_stats_unavailable: bool,
        samples: &[InboundIpMinuteSample],
        geo_resolver: &dyn GeoLookup,
        allow_geo_reuse: bool,
    ) -> Result<(), StoreError> {
        let changed = self.inbound_ip_usage.record_minute_samples(
            minute,
            online_stats_unavailable,
            samples,
            geo_resolver,
            allow_geo_reuse,
        );
        if changed {
            self.save_inbound_ip_usage()?;
        }
        Ok(())
    }

    pub fn prune_inbound_ip_usage_memberships(&mut self) -> Result<(), StoreError> {
        let allowed_membership_keys = self
            .state
            .node_user_endpoint_memberships
            .iter()
            .map(|membership| membership_key(&membership.user_id, &membership.endpoint_id))
            .collect::<BTreeSet<_>>();
        if self.inbound_ip_usage.normalize(&allowed_membership_keys) {
            self.save_inbound_ip_usage()?;
        }
        Ok(())
    }

    pub fn clear_endpoint_tcp_connection_usage(
        &mut self,
        endpoint_id: &str,
    ) -> Result<(), StoreError> {
        if self.tcp_connection_usage.clear_endpoint(endpoint_id) {
            self.save_tcp_connection_usage()?;
        }
        Ok(())
    }

    pub fn clear_node_tcp_connection_usage(&mut self, node_id: &str) -> Result<(), StoreError> {
        if self.tcp_connection_usage.clear_node(node_id) {
            self.save_tcp_connection_usage()?;
        }
        Ok(())
    }

    pub fn clear_node_inbound_ip_usage(&mut self, node_id: &str) -> Result<(), StoreError> {
        if self.inbound_ip_usage.clear_node(node_id) {
            self.save_inbound_ip_usage()?;
        }
        Ok(())
    }

    pub fn record_tcp_connection_usage_samples(
        &mut self,
        minute: chrono::DateTime<chrono::Utc>,
        linux_only: bool,
        warning: Option<TcpConnectionUsageWarning>,
        samples: &[TcpConnectionMinuteSample],
    ) -> Result<(), StoreError> {
        let changed = self
            .tcp_connection_usage
            .record_minute_samples(minute, linux_only, warning, samples);
        if changed {
            self.save_tcp_connection_usage()?;
        }
        Ok(())
    }

    pub fn prune_tcp_connection_usage_endpoints(&mut self) -> Result<(), StoreError> {
        let allowed_endpoints = self
            .state
            .endpoints
            .values()
            .map(|endpoint| {
                (
                    endpoint.endpoint_id.clone(),
                    TcpConnectionEndpointView {
                        node_id: endpoint.node_id.clone(),
                        endpoint_id: endpoint.endpoint_id.clone(),
                        endpoint_tag: endpoint.tag.clone(),
                        port: endpoint.port,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        if self.tcp_connection_usage.normalize(&allowed_endpoints) {
            self.save_tcp_connection_usage()?;
        }
        Ok(())
    }

    pub fn update_usage<R>(
        &mut self,
        f: impl FnOnce(&mut PersistedUsage) -> R,
    ) -> Result<R, StoreError> {
        let out = f(&mut self.usage);
        self.save_usage()?;
        Ok(out)
    }

    pub fn get_membership_usage(&self, membership_key: &str) -> Option<MembershipUsage> {
        self.usage.memberships.get(membership_key).cloned()
    }

    pub fn clear_membership_usage(&mut self, membership_key: &str) -> Result<(), StoreError> {
        if self.usage.memberships.remove(membership_key).is_some() {
            self.save_usage()?;
        }
        Ok(())
    }

    pub fn set_quota_banned(
        &mut self,
        membership_key: &str,
        banned_at: String,
    ) -> Result<(), StoreError> {
        let entry = self
            .usage
            .memberships
            .entry(membership_key.to_string())
            .or_insert_with(|| MembershipUsage {
                cycle_start_at: banned_at.clone(),
                cycle_end_at: banned_at.clone(),
                used_bytes: 0,
                last_uplink_total: 0,
                last_downlink_total: 0,
                last_seen_at: banned_at.clone(),
                quota_banned: false,
                quota_banned_at: None,
            });

        entry.quota_banned = true;
        entry.quota_banned_at = Some(banned_at);
        self.save_usage()?;
        Ok(())
    }

    pub fn clear_quota_banned(&mut self, membership_key: &str) -> Result<(), StoreError> {
        if let Some(entry) = self.usage.memberships.get_mut(membership_key) {
            entry.quota_banned = false;
            entry.quota_banned_at = None;
            self.save_usage()?;
        }
        Ok(())
    }

    pub fn get_user_credential_epoch_applied(&self, user_id: &str) -> u32 {
        self.usage
            .user_credential_epochs_applied
            .get(user_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn set_user_credential_epoch_applied(
        &mut self,
        user_id: &str,
        credential_epoch: u32,
    ) -> Result<(), StoreError> {
        self.usage
            .user_credential_epochs_applied
            .insert(user_id.to_string(), credential_epoch);
        self.save_usage()?;
        Ok(())
    }

    pub fn get_endpoint_users_applied(&self, endpoint_id: &str) -> BTreeSet<String> {
        self.usage
            .endpoint_users_applied
            .get(endpoint_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn get_node_pacing(&self, node_id: &str) -> Option<NodePacing> {
        self.usage.node_pacing.get(node_id).cloned()
    }

    pub fn set_node_pacing(
        &mut self,
        node_id: String,
        pacing: NodePacing,
    ) -> Result<(), StoreError> {
        self.usage.node_pacing.insert(node_id, pacing);
        self.save_usage()?;
        Ok(())
    }

    pub fn clear_node_pacing(&mut self, node_id: &str) -> Result<(), StoreError> {
        if self.usage.node_pacing.remove(node_id).is_some() {
            self.save_usage()?;
        }
        Ok(())
    }

    pub fn get_user_node_pacing(&self, user_id: &str, node_id: &str) -> Option<UserNodePacing> {
        self.usage
            .user_node_pacing
            .get(user_id)
            .and_then(|m| m.get(node_id))
            .cloned()
    }

    pub fn set_user_node_pacing(
        &mut self,
        user_id: String,
        node_id: String,
        pacing: UserNodePacing,
    ) -> Result<(), StoreError> {
        self.usage
            .user_node_pacing
            .entry(user_id)
            .or_default()
            .insert(node_id, pacing);
        self.save_usage()?;
        Ok(())
    }

    pub fn clear_user_node_pacing_for_node(&mut self, node_id: &str) -> Result<(), StoreError> {
        let mut changed = false;
        for (_user_id, nodes) in self.usage.user_node_pacing.iter_mut() {
            if nodes.remove(node_id).is_some() {
                changed = true;
            }
        }
        self.usage
            .user_node_pacing
            .retain(|_user_id, nodes| !nodes.is_empty());
        if changed {
            self.save_usage()?;
        }
        Ok(())
    }

    pub fn apply_membership_usage_sample(
        &mut self,
        membership_key: &str,
        cycle_start_at: String,
        cycle_end_at: String,
        uplink_total: u64,
        downlink_total: u64,
        seen_at: String,
    ) -> Result<UsageSnapshot, StoreError> {
        let used_bytes = {
            let entry = self
                .usage
                .memberships
                .entry(membership_key.to_string())
                .or_insert_with(|| MembershipUsage {
                    cycle_start_at: cycle_start_at.clone(),
                    cycle_end_at: cycle_end_at.clone(),
                    used_bytes: uplink_total.saturating_add(downlink_total),
                    last_uplink_total: uplink_total,
                    last_downlink_total: downlink_total,
                    last_seen_at: seen_at.clone(),
                    quota_banned: false,
                    quota_banned_at: None,
                });

            if entry.cycle_start_at != cycle_start_at || entry.cycle_end_at != cycle_end_at {
                entry.cycle_start_at = cycle_start_at.clone();
                entry.cycle_end_at = cycle_end_at.clone();
                entry.used_bytes = 0;
                entry.last_uplink_total = uplink_total;
                entry.last_downlink_total = downlink_total;
                entry.last_seen_at = seen_at.clone();
                entry.used_bytes
            } else if uplink_total < entry.last_uplink_total
                || downlink_total < entry.last_downlink_total
            {
                // Counter reset / xray restart: don't subtract, just reset the baseline.
                entry.last_uplink_total = uplink_total;
                entry.last_downlink_total = downlink_total;
                entry.last_seen_at = seen_at.clone();
                entry.used_bytes
            } else {
                let delta_up = uplink_total - entry.last_uplink_total;
                let delta_down = downlink_total - entry.last_downlink_total;
                entry.used_bytes = entry
                    .used_bytes
                    .saturating_add(delta_up.saturating_add(delta_down));
                entry.last_uplink_total = uplink_total;
                entry.last_downlink_total = downlink_total;
                entry.last_seen_at = seen_at.clone();
                entry.used_bytes
            }
        };

        self.save_usage()?;
        Ok(UsageSnapshot {
            cycle_start_at,
            cycle_end_at,
            used_bytes,
        })
    }

    pub fn build_endpoint(
        &self,
        node_id: String,
        kind: EndpointKind,
        port: u16,
        meta: serde_json::Value,
    ) -> Result<Endpoint, StoreError> {
        let endpoint_id = new_ulid_string();
        let tag = endpoint_tag(&kind, &endpoint_id);

        let meta = build_endpoint_meta(&kind, meta)?;
        Ok(Endpoint {
            endpoint_id,
            node_id,
            tag,
            kind,
            port,
            meta,
        })
    }

    pub fn create_endpoint(
        &mut self,
        node_id: String,
        kind: EndpointKind,
        port: u16,
        meta: serde_json::Value,
    ) -> Result<Endpoint, StoreError> {
        let endpoint = self.build_endpoint(node_id, kind, port, meta)?;
        DesiredStateCommand::UpsertEndpoint {
            endpoint: endpoint.clone(),
            expected: None,
        }
        .apply(&mut self.state)?;
        self.save()?;
        Ok(endpoint)
    }

    pub fn build_user(
        &self,
        display_name: String,
        quota_reset: Option<UserQuotaReset>,
    ) -> Result<User, StoreError> {
        let quota_reset = quota_reset.unwrap_or_default();
        validate_user_quota_reset(&quota_reset)?;

        let user_id = new_ulid_string();
        let subscription_token = format!("sub_{}", new_ulid_string());

        Ok(User {
            user_id,
            display_name,
            subscription_token,
            credential_epoch: 0,
            priority_tier: Default::default(),
            quota_reset,
        })
    }

    pub fn create_user(
        &mut self,
        display_name: String,
        quota_reset: Option<UserQuotaReset>,
    ) -> Result<User, StoreError> {
        let user = self.build_user(display_name, quota_reset)?;
        DesiredStateCommand::UpsertUser { user: user.clone() }.apply(&mut self.state)?;
        self.save()?;
        Ok(user)
    }

    pub fn get_user_node_quota_limit_bytes(&self, user_id: &str, node_id: &str) -> Option<u64> {
        self.state
            .user_node_quotas
            .get(user_id)
            .and_then(|m| m.get(node_id).and_then(|cfg| cfg.quota_limit_bytes))
    }

    pub fn get_user_node_quota_reset_source(
        &self,
        user_id: &str,
        node_id: &str,
    ) -> Option<QuotaResetSource> {
        self.state
            .user_node_quotas
            .get(user_id)
            .and_then(|m| m.get(node_id).map(|cfg| cfg.quota_reset_source.clone()))
    }

    pub fn get_user_node_weight(&self, user_id: &str, node_id: &str) -> Option<u16> {
        self.state
            .user_node_weights
            .get(user_id)
            .and_then(|m| m.get(node_id).map(|cfg| cfg.weight))
    }

    pub fn get_user_global_weight(&self, user_id: &str) -> Option<u16> {
        self.state
            .user_global_weights
            .get(user_id)
            .map(|cfg| cfg.weight)
    }

    pub fn resolve_user_global_weight(&self, user_id: &str) -> u16 {
        self.get_user_global_weight(user_id)
            .unwrap_or(crate::quota_policy::DEFAULT_USER_NODE_WEIGHT)
    }

    pub fn is_node_weight_inherit_global(&self, node_id: &str) -> bool {
        self.state
            .node_weight_policies
            .get(node_id)
            .map(|cfg| cfg.inherit_global)
            .unwrap_or(true)
    }

    pub fn node_weight_policy_config(&self, node_id: &str) -> NodeWeightPolicyConfig {
        self.state
            .node_weight_policies
            .get(node_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn has_node_weight_policy(&self, node_id: &str) -> bool {
        self.state.node_weight_policies.contains_key(node_id)
    }

    pub fn resolve_user_node_weight(&self, user_id: &str, node_id: &str) -> u16 {
        let global_weight = self.resolve_user_global_weight(user_id);
        if self.is_node_weight_inherit_global(node_id) {
            return global_weight;
        }
        self.get_user_node_weight(user_id, node_id)
            .unwrap_or(global_weight)
    }

    pub fn list_user_node_weights(&self, user_id: &str) -> Result<Vec<(String, u16)>, StoreError> {
        if !self.state.users.contains_key(user_id) {
            return Err(DomainError::MissingUser {
                user_id: user_id.to_string(),
            }
            .into());
        }

        let mut out = Vec::new();
        if let Some(nodes) = self.state.user_node_weights.get(user_id) {
            for (node_id, cfg) in nodes {
                out.push((node_id.clone(), cfg.weight));
            }
        }
        Ok(out)
    }

    pub fn list_user_node_quotas(&self, user_id: &str) -> Result<Vec<UserNodeQuota>, StoreError> {
        if !self.state.users.contains_key(user_id) {
            return Err(DomainError::MissingUser {
                user_id: user_id.to_string(),
            }
            .into());
        }

        let mut out = Vec::new();
        if let Some(nodes) = self.state.user_node_quotas.get(user_id) {
            for (node_id, cfg) in nodes {
                let Some(quota_limit_bytes) = cfg.quota_limit_bytes else {
                    continue;
                };
                out.push(UserNodeQuota {
                    user_id: user_id.to_string(),
                    node_id: node_id.clone(),
                    quota_limit_bytes,
                    quota_reset_source: cfg.quota_reset_source.clone(),
                });
            }
        }
        Ok(out)
    }

    pub fn list_nodes(&self) -> Vec<Node> {
        self.state.nodes.values().cloned().collect()
    }

    pub fn get_node(&self, node_id: &str) -> Option<Node> {
        self.state.nodes.get(node_id).cloned()
    }

    pub fn list_reality_domains(&self) -> Vec<RealityDomain> {
        self.state.reality_domains.clone()
    }

    pub fn get_reality_domain(&self, domain_id: &str) -> Option<RealityDomain> {
        self.state
            .reality_domains
            .iter()
            .find(|d| d.domain_id == domain_id)
            .cloned()
    }

    pub fn upsert_node(&mut self, node: Node) -> Result<Node, StoreError> {
        DesiredStateCommand::UpsertNode {
            node: node.clone(),
            join_session: None,
        }
        .apply(&mut self.state)?;
        self.save()?;
        Ok(node)
    }

    pub fn list_endpoints(&self) -> Vec<Endpoint> {
        self.state.endpoints.values().cloned().collect()
    }

    pub fn get_endpoint(&self, endpoint_id: &str) -> Option<Endpoint> {
        self.state.endpoints.get(endpoint_id).cloned()
    }

    pub fn list_service_monitors(&self) -> Vec<ServiceMonitor> {
        self.state.service_monitors.values().cloned().collect()
    }

    pub fn get_service_monitor(&self, monitor_id: &str) -> Option<ServiceMonitor> {
        self.state.service_monitors.get(monitor_id).cloned()
    }

    pub fn delete_endpoint(&mut self, endpoint_id: &str) -> Result<bool, StoreError> {
        let out = DesiredStateCommand::DeleteEndpoint {
            endpoint_id: endpoint_id.to_string(),
        }
        .apply(&mut self.state)?;
        let DesiredStateApplyResult::EndpointDeleted { deleted } = out else {
            unreachable!("delete endpoint must return EndpointDeleted");
        };
        if deleted {
            self.save()?;
        }
        Ok(deleted)
    }

    pub fn rotate_vless_reality_short_id(
        &mut self,
        endpoint_id: &str,
    ) -> Result<Option<RotateShortIdResult>, StoreError> {
        let mut rng = rand::rngs::OsRng;
        self.rotate_vless_reality_short_id_with_rng(endpoint_id, &mut rng)
    }

    pub fn build_rotate_vless_reality_short_id_command<R: rand::RngCore + rand::CryptoRng>(
        &self,
        endpoint_id: &str,
        rng: &mut R,
    ) -> Result<Option<(DesiredStateCommand, RotateShortIdResult)>, StoreError> {
        let mut endpoint = match self.state.endpoints.get(endpoint_id) {
            Some(endpoint) => endpoint.clone(),
            None => return Ok(None),
        };
        let expected = endpoint.clone();

        debug_assert_eq!(endpoint.kind, EndpointKind::VlessRealityVisionTcp);

        let had_mihomo_smux = endpoint.meta.get("mihomo_smux").is_some();
        let mut meta: VlessRealityVisionTcpEndpointMeta =
            serde_json::from_value(endpoint.meta.clone())?;

        let out = rotate_short_ids_in_place(&mut meta.short_ids, &mut meta.active_short_id, rng);

        endpoint.meta = serialize_vless_meta_preserving_smux(meta, had_mihomo_smux)?;

        Ok(Some((
            DesiredStateCommand::UpsertEndpoint {
                endpoint,
                expected: Some(expected),
            },
            out,
        )))
    }

    fn rotate_vless_reality_short_id_with_rng<R: rand::RngCore + rand::CryptoRng>(
        &mut self,
        endpoint_id: &str,
        rng: &mut R,
    ) -> Result<Option<RotateShortIdResult>, StoreError> {
        let Some((cmd, out)) =
            self.build_rotate_vless_reality_short_id_command(endpoint_id, rng)?
        else {
            return Ok(None);
        };

        cmd.apply(&mut self.state)?;
        self.save()?;
        Ok(Some(out))
    }

    pub fn list_users(&self) -> Vec<User> {
        self.state.users.values().cloned().collect()
    }

    pub fn get_user(&self, user_id: &str) -> Option<User> {
        self.state.users.get(user_id).cloned()
    }

    pub fn get_user_mihomo_profile(&self, user_id: &str) -> Option<UserMihomoProfile> {
        self.state.user_mihomo_profiles.get(user_id).cloned()
    }

    pub fn get_node_egress_probe(&self, node_id: &str) -> Option<NodeEgressProbeState> {
        self.state.node_egress_probes.get(node_id).cloned()
    }

    pub fn list_node_egress_probes(&self) -> BTreeMap<String, NodeEgressProbeState> {
        self.state.node_egress_probes.clone()
    }

    pub fn mihomo_delivery_mode(&self) -> MihomoDeliveryMode {
        self.state.mihomo_delivery_mode
    }

    pub fn mihomo_resource_allow_private_targets(&self) -> bool {
        self.state.mihomo_resource_allow_private_targets
    }

    pub fn get_user_by_subscription_token(&self, subscription_token: &str) -> Option<User> {
        self.state
            .users
            .values()
            .find(|u| u.subscription_token == subscription_token)
            .cloned()
    }

    pub fn list_node_users_with_endpoint_ids(&self, node_id: &str) -> Vec<(String, Vec<String>)> {
        let mut by_user = BTreeMap::<String, Vec<String>>::new();
        for membership in self.state.node_user_endpoint_memberships.iter() {
            if membership.node_id != node_id {
                continue;
            }
            by_user
                .entry(membership.user_id.clone())
                .or_default()
                .push(membership.endpoint_id.clone());
        }
        for endpoint_ids in by_user.values_mut() {
            endpoint_ids.sort();
            endpoint_ids.dedup();
        }
        by_user.into_iter().collect()
    }

    pub fn delete_user(&mut self, user_id: &str) -> Result<bool, StoreError> {
        let out = DesiredStateCommand::DeleteUser {
            user_id: user_id.to_string(),
        }
        .apply(&mut self.state)?;
        let DesiredStateApplyResult::UserDeleted { deleted } = out else {
            unreachable!("delete user must return UserDeleted");
        };
        if deleted {
            self.save()?;
        }
        Ok(deleted)
    }

    pub fn reset_user_token(&mut self, user_id: &str) -> Result<Option<String>, StoreError> {
        let subscription_token = format!("sub_{}", new_ulid_string());
        let out = DesiredStateCommand::ResetUserSubscriptionToken {
            user_id: user_id.to_string(),
            subscription_token: subscription_token.clone(),
        }
        .apply(&mut self.state)?;
        let DesiredStateApplyResult::UserTokenReset { applied } = out else {
            unreachable!("reset user token must return UserTokenReset");
        };
        if applied {
            self.save()?;
            Ok(Some(subscription_token))
        } else {
            Ok(None)
        }
    }

    pub fn list_user_access(
        &self,
        user_id: &str,
    ) -> Result<Vec<NodeUserEndpointMembership>, StoreError> {
        if !self.state.users.contains_key(user_id) {
            return Err(DomainError::MissingUser {
                user_id: user_id.to_string(),
            }
            .into());
        }
        let mut items: Vec<NodeUserEndpointMembership> = self
            .state
            .node_user_endpoint_memberships
            .iter()
            .filter(|m| m.user_id == user_id)
            .cloned()
            .collect();
        items.sort_by(|a, b| a.endpoint_id.cmp(&b.endpoint_id));
        Ok(items)
    }

    pub fn list_user_auto_assign_endpoint_kinds(
        &self,
        user_id: &str,
    ) -> Result<Vec<EndpointKind>, StoreError> {
        if !self.state.users.contains_key(user_id) {
            return Err(DomainError::MissingUser {
                user_id: user_id.to_string(),
            }
            .into());
        }

        Ok(self
            .state
            .user_auto_assign_endpoint_kinds
            .get(user_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect())
    }
}

fn endpoint_tag(kind: &EndpointKind, endpoint_id: &str) -> String {
    let kind_short = match kind {
        EndpointKind::VlessRealityVisionTcp => "vless-vision",
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => "ss2022",
        EndpointKind::Hysteria2 => "hysteria2",
    };
    format!("{kind_short}-{endpoint_id}")
}

#[cfg(test)]
mod tests;
