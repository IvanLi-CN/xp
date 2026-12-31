//! Public subscription routes: `/api/sub/{token}` and its projections.
//!
//! The handlers, their response helpers and the origin resolution they need are only used
//! here, so they live beside each other instead of inside the router module.

use super::*;
use crate::protocol::{
    Hysteria2EndpointMeta, SS2022_METHOD_2022_BLAKE3_AES_128_GCM, Ss2022EndpointMeta,
    VLESS_XHTTP_PATH, VlessRealityTransport, VlessRealityVisionTcpEndpointMeta,
};
use axum::http::HeaderValue;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Deserialize)]
pub(super) struct SubscriptionQuery {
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
    virtual_lans: Vec<crate::domain::VirtualLan>,
    virtual_lan_peers: Vec<crate::domain::VirtualLanPeer>,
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
    let virtual_lans = store.list_virtual_lans();
    let virtual_lan_peers = store.list_virtual_lan_peers();
    Ok(SubscriptionContext {
        user,
        memberships,
        endpoints,
        nodes,
        node_egress_probes,
        mihomo_profile,
        virtual_lans,
        virtual_lan_peers,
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
        | other @ subscription::SubscriptionError::MihomoInvalidXpOptions { .. }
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

pub(super) fn resolve_request_origin(headers: &HeaderMap, fallback_api_base_url: &str) -> String {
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

pub(super) async fn get_subscription(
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

pub(super) async fn get_subscription_mihomo_provider(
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

pub(super) async fn get_subscription_mihomo_provider_system(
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

/// `xp-client` reads one document per pull; this is the managed-client SPEC contract.
const PROJECTION_SCHEMA_VERSION: u32 = 1;
/// The cycle XP suggests when the router has no interval of its own.
const SUGGESTED_REFRESH_SECS: u64 = 86_400;
/// Headers a client volunteers. They label a device in the pull log and authorize nothing.
const CLIENT_DEVICE_HEADER: &str = "x-xp-client-device";
const CLIENT_VERSION_HEADER: &str = "x-xp-client-version";
const CLIENT_PEER_KEY_HEADER: &str = "x-xp-client-peer-key";
const CLIENT_PEER_NAME_HEADER: &str = "x-xp-client-peer-name";

#[derive(Debug, Serialize)]
struct ClientProjection {
    schema_version: u32,
    generation: String,
    endpoints: Vec<ClientProjectionEndpoint>,
    policy: ClientProjectionPolicy,
    quota: ClientProjectionQuota,
    #[serde(skip_serializing_if = "Option::is_none")]
    virtual_lans: Option<Vec<super::virtual_lan_projection::ClientProjectionVirtualLan>>,
}

#[derive(Debug, Serialize)]
struct ClientProjectionEndpoint {
    id: String,
    name: String,
    node_id: String,
    node_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<crate::state::NodeSubscriptionRegion>,
    address: String,
    transport: ClientProjectionTransport,
}

/// One endpoint in the shape `xp-client` stores, minus the client-local REALITY key.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ClientProjectionTransport {
    Reality {
        server_name: String,
        server_public_key: String,
        short_id: String,
        path: String,
        uuid: String,
    },
    Ss2022 {
        server_psk: String,
        user_psk: String,
    },
    Hysteria2 {
        server_name: String,
        auth: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cert_pin_sha256: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        obfs_password: Option<String>,
    },
    /// An endpoint this client cannot dial. It stays in the document so the set remains
    /// authoritative, and the client reports it as skipped instead of guessing.
    Unsupported { reason: String },
}

#[derive(Debug, Serialize)]
struct ClientProjectionPolicy {
    interval_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_selected: Option<String>,
    names: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct ClientProjectionQuota {
    read_only: bool,
    /// Usage stays on the node that measured it, so this block carries limits only.
    usage_included: bool,
    limits: Vec<ClientProjectionQuotaLimit>,
}

#[derive(Debug, Serialize)]
struct ClientProjectionQuotaLimit {
    node_id: String,
    quota_limit_bytes: u64,
    quota_reset: NodeQuotaReset,
}

/// `GET /api/sub/{token}/xp-client`: the membership set the Mihomo projection renders,
/// in the shape a router client consumes (ADR 0053).
pub(super) async fn get_client_projection(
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
    let valid_peer_key = first_header_value(&headers, CLIENT_PEER_KEY_HEADER)
        .filter(|key| crate::domain::validate_peer_public_key(key).is_ok());
    let projection = build_client_projection(
        ca_key_pem,
        &state.cluster.cluster_id,
        &ctx,
        valid_peer_key.as_deref(),
    )?;
    // A pull that could not be built is not a success, so the device log follows the build.
    record_pull(&headers, &ctx.user.user_id);
    if let Some(peer_key) = valid_peer_key.as_deref() {
        let peer_name = first_header_value(&headers, CLIENT_PEER_NAME_HEADER);
        let version = first_header_value(&headers, CLIENT_VERSION_HEADER)
            .unwrap_or_else(|| "unknown".to_string());
        state
            .vlan_candidates
            .record(&ctx.user.user_id, peer_key, peer_name.as_deref(), &version);
    }
    let mut response = Json(projection).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// Logs the pull for the device view. A missing or malformed header only skips the log:
/// the device id is a label, so a bad one must never fail a pull.
fn record_pull(headers: &HeaderMap, user_id: &str) {
    let Some(device_id) = first_header_value(headers, CLIENT_DEVICE_HEADER) else {
        return;
    };
    let version =
        first_header_value(headers, CLIENT_VERSION_HEADER).unwrap_or_else(|| "unknown".to_string());
    client_devices::record(user_id, &device_id, &version);
}

fn build_client_projection(
    ca_key_pem: &str,
    cluster_id: &str,
    ctx: &SubscriptionContext,
    peer_public_key: Option<&str>,
) -> Result<ClientProjection, ApiError> {
    let endpoints_by_id: HashMap<&str, &Endpoint> = ctx
        .endpoints
        .iter()
        .map(|endpoint| (endpoint.endpoint_id.as_str(), endpoint))
        .collect();
    let nodes_by_id: HashMap<&str, &Node> = ctx
        .nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    let user = &ctx.user;
    let vless_uuid =
        crate::credentials::derive_vless_uuid(ca_key_pem, &user.user_id, user.credential_epoch)
            .map_err(|error| ApiError::internal(format!("derive vless uuid: {error}")))?;
    let ss2022_user_psk = crate::credentials::derive_ss2022_user_psk_b64(
        ca_key_pem,
        &user.user_id,
        user.credential_epoch,
    )
    .map_err(|error| ApiError::internal(format!("derive ss2022 psk: {error}")))?;
    let hysteria2_password = crate::credentials::derive_hysteria2_password(
        ca_key_pem,
        &user.user_id,
        user.credential_epoch,
    )
    .map_err(|error| ApiError::internal(format!("derive hysteria2 password: {error}")))?;

    struct PendingProjectionEndpoint<'a> {
        endpoint: &'a Endpoint,
        node: &'a Node,
        region: Option<crate::state::NodeSubscriptionRegion>,
        address: String,
        transport: ClientProjectionTransport,
    }

    let mut pending = Vec::with_capacity(ctx.memberships.len());
    let mut budgeted_nodes: BTreeMap<&str, &Node> = BTreeMap::new();
    for membership in &ctx.memberships {
        let endpoint = endpoints_by_id
            .get(membership.endpoint_id.as_str())
            .copied()
            .ok_or_else(|| {
                ApiError::internal(format!(
                    "membership names an unknown endpoint {}",
                    membership.endpoint_id
                ))
            })?;
        let node = nodes_by_id
            .get(endpoint.node_id.as_str())
            .copied()
            .ok_or_else(|| {
                ApiError::internal(format!(
                    "endpoint {} names an unknown node {}",
                    endpoint.endpoint_id, endpoint.node_id
                ))
            })?;
        let region = ctx
            .node_egress_probes
            .get(&node.node_id)
            .filter(|probe| {
                probe.last_success_at.is_some() && probe.classification_invalidated_at.is_none()
            })
            .map(|probe| probe.subscription_region);
        budgeted_nodes.insert(node.node_id.as_str(), node);
        let (host, transport) = match &endpoint.kind {
            EndpointKind::VlessRealityVisionTcp => reality_transport(endpoint, node, &vless_uuid)?,
            EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
                ss2022_transport(endpoint, node, &ss2022_user_psk)?
            }
            EndpointKind::Hysteria2 => {
                hysteria2_transport(endpoint, node, &user.user_id, &hysteria2_password)?
            }
        };
        // `host:port` has to parse back into one address: a bare IPv6 literal needs brackets,
        // and an endpoint whose node publishes no access host has nothing to dial.
        if host.trim().is_empty() {
            // One unusable endpoint must not fail the whole document: the rest of the user's
            // exits are still dialable, and the entry says why it is not.
            pending.push(PendingProjectionEndpoint {
                endpoint,
                node,
                region,
                address: String::new(),
                transport: ClientProjectionTransport::Unsupported {
                    reason: "endpoint names a node with no access host".to_string(),
                },
            });
            continue;
        }
        pending.push(PendingProjectionEndpoint {
            endpoint,
            node,
            region,
            address: format!("{}:{}", bracket_host(&host), endpoint.port),
            transport,
        });
    }

    let node_labels = build_projection_node_labels(budgeted_nodes.values().copied());
    let endpoint_ids: BTreeSet<&str> = pending
        .iter()
        .map(|entry| entry.endpoint.endpoint_id.as_str())
        .collect();
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    let mut allocated_names: HashMap<&str, String> = HashMap::with_capacity(pending.len());

    // Pass 1: preserve custom tags before assigning concise defaults to system-tagged endpoints.
    let mut custom_indices: Vec<usize> = pending
        .iter()
        .enumerate()
        .filter(|(_, entry)| !is_default_endpoint_tag(entry.endpoint))
        .map(|(idx, _)| idx)
        .collect();
    custom_indices.sort_by(|&a, &b| {
        let a_unsup = matches!(
            pending[a].transport,
            ClientProjectionTransport::Unsupported { .. }
        );
        let b_unsup = matches!(
            pending[b].transport,
            ClientProjectionTransport::Unsupported { .. }
        );
        (a_unsup, pending[a].endpoint.endpoint_id.as_str())
            .cmp(&(b_unsup, pending[b].endpoint.endpoint_id.as_str()))
    });
    for idx in custom_indices {
        let entry = &pending[idx];
        let raw = entry.endpoint.tag.trim();
        let node_label = node_labels
            .get(&entry.node.node_id)
            .map(String::as_str)
            .unwrap_or("node");
        let name = if !is_reserved_projection_name(raw)
            && !endpoint_ids.contains(raw)
            && !used_names.contains(raw)
        {
            used_names.insert(raw.to_owned());
            raw.to_owned()
        } else {
            allocate_unique_projection_name(
                &format!("{node_label}-{raw}"),
                &mut used_names,
                &endpoint_ids,
            )
        };
        allocated_names.insert(entry.endpoint.endpoint_id.as_str(), name);
    }

    // Pass 2: assign `{node}-{protocol}` defaults, preferring dialable endpoints over unsupported.
    let mut default_indices: Vec<usize> = pending
        .iter()
        .enumerate()
        .filter(|(_, entry)| is_default_endpoint_tag(entry.endpoint))
        .map(|(idx, _)| idx)
        .collect();
    default_indices.sort_by(|&a, &b| {
        let a_unsup = matches!(
            pending[a].transport,
            ClientProjectionTransport::Unsupported { .. }
        );
        let b_unsup = matches!(
            pending[b].transport,
            ClientProjectionTransport::Unsupported { .. }
        );
        (a_unsup, pending[a].endpoint.endpoint_id.as_str())
            .cmp(&(b_unsup, pending[b].endpoint.endpoint_id.as_str()))
    });
    for idx in default_indices {
        let entry = &pending[idx];
        let node_label = node_labels
            .get(&entry.node.node_id)
            .map(String::as_str)
            .unwrap_or("node");
        let base = format!(
            "{node_label}-{}",
            projection_protocol_short(&entry.endpoint.kind)
        );
        let name = allocate_unique_projection_name(&base, &mut used_names, &endpoint_ids);
        allocated_names.insert(entry.endpoint.endpoint_id.as_str(), name);
    }

    let mut endpoints: Vec<ClientProjectionEndpoint> = pending
        .into_iter()
        .map(|entry| {
            let name = allocated_names
                .remove(entry.endpoint.endpoint_id.as_str())
                .expect("every pending endpoint received a name");
            ClientProjectionEndpoint {
                id: entry.endpoint.endpoint_id.clone(),
                name,
                node_id: entry.node.node_id.clone(),
                node_name: entry.node.node_name.clone(),
                region: entry.region,
                address: entry.address,
                transport: entry.transport,
            }
        })
        .collect();
    // The document is the only ordering the client sees, so the order is part of the contract.
    endpoints.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));

    // Node budgets are cluster facts the router can show. Usage is not: it is measured on
    // the node that carries the traffic, so the document says so instead of guessing.
    let limits = budgeted_nodes
        .values()
        .map(|node| ClientProjectionQuotaLimit {
            node_id: node.node_id.clone(),
            quota_limit_bytes: node.quota_limit_bytes,
            quota_reset: node.quota_reset.clone(),
        })
        .collect();
    let virtual_lans = peer_public_key.map(|key| {
        super::virtual_lan_projection::build_virtual_lans(
            super::virtual_lan_projection::VirtualLanProjectionInput {
                cluster_id,
                user_id: &user.user_id,
                peer_public_key: key,
                memberships: &ctx.memberships,
                endpoints: &ctx.endpoints,
                nodes: &ctx.nodes,
                virtual_lans: &ctx.virtual_lans,
                virtual_lan_peers: &ctx.virtual_lan_peers,
            },
        )
    });
    let mut projection = ClientProjection {
        schema_version: PROJECTION_SCHEMA_VERSION,
        generation: String::new(),
        endpoints,
        policy: ClientProjectionPolicy {
            interval_secs: SUGGESTED_REFRESH_SECS,
            preferred_selected: None,
            names: BTreeMap::new(),
        },
        quota: ClientProjectionQuota {
            read_only: true,
            usage_included: false,
            limits,
        },
        virtual_lans,
    };
    projection.generation = projection_generation(&projection)?;
    Ok(projection)
}

fn default_endpoint_tag_prefix(kind: &EndpointKind) -> &'static str {
    match kind {
        EndpointKind::VlessRealityVisionTcp => "vless-vision",
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => "ss2022",
        EndpointKind::Hysteria2 => "hysteria2",
    }
}

fn is_default_endpoint_tag(endpoint: &Endpoint) -> bool {
    let tag = endpoint.tag.trim();
    tag.is_empty()
        || tag
            == format!(
                "{}-{}",
                default_endpoint_tag_prefix(&endpoint.kind),
                endpoint.endpoint_id
            )
}

fn projection_protocol_short(kind: &EndpointKind) -> &'static str {
    match kind {
        EndpointKind::VlessRealityVisionTcp => "reality",
        EndpointKind::Hysteria2 => "hy2",
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => "ss",
    }
}

fn is_reserved_projection_name(name: &str) -> bool {
    name == "__xp_direct__"
        || matches!(
            name.to_ascii_uppercase().as_str(),
            "DIRECT" | "REJECT" | "REJECT-DROP" | "GLOBAL" | "PROXY" | "PASS" | "COMPATIBLE"
        )
}

fn build_projection_node_labels<'a>(
    nodes: impl IntoIterator<Item = &'a Node>,
) -> BTreeMap<String, String> {
    let mut ordered: Vec<&'a Node> = nodes.into_iter().collect();
    ordered.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    let mut used = BTreeSet::new();
    let mut labels = BTreeMap::new();
    for node in ordered {
        let trimmed = node.node_name.trim();
        let base = if trimmed.is_empty() { "node" } else { trimmed };
        let mut candidate = base.to_owned();
        let mut seq = 2usize;
        while !used.insert(candidate.clone()) {
            candidate = format!("{base}-{seq}");
            seq += 1;
        }
        labels.insert(node.node_id.clone(), candidate);
    }
    labels
}

fn allocate_unique_projection_name(
    base: &str,
    used: &mut BTreeSet<String>,
    endpoint_ids: &BTreeSet<&str>,
) -> String {
    let mut candidate = base.to_owned();
    let mut seq = 2usize;
    while is_reserved_projection_name(&candidate)
        || endpoint_ids.contains(candidate.as_str())
        || !used.insert(candidate.clone())
    {
        candidate = format!("{base}-{seq}");
        seq += 1;
    }
    candidate
}

fn reality_transport(
    endpoint: &Endpoint,
    node: &Node,
    uuid: &str,
) -> Result<(String, ClientProjectionTransport), ApiError> {
    let meta: VlessRealityVisionTcpEndpointMeta = serde_json::from_value(endpoint.meta.clone())
        .map_err(|error| {
            ApiError::internal(format!("endpoint {} meta: {error}", endpoint.endpoint_id))
        })?;
    if meta.transport != VlessRealityTransport::Xhttp {
        return Ok((
            node.access_host.clone(),
            ClientProjectionTransport::Unsupported {
                reason: "reality vision_tcp is not served by xp-client".to_string(),
            },
        ));
    }
    let unsupported = |reason: &str| {
        (
            node.access_host.clone(),
            ClientProjectionTransport::Unsupported {
                reason: reason.to_string(),
            },
        )
    };
    let Some(server_name) = meta.reality.server_names.first().cloned() else {
        return Ok(unsupported("reality endpoint advertises no server name"));
    };
    if meta.active_short_id.is_empty() {
        return Ok(unsupported("reality endpoint has no active short id"));
    }
    Ok((
        node.access_host.clone(),
        ClientProjectionTransport::Reality {
            server_name,
            server_public_key: meta.reality_keys.public_key.clone(),
            short_id: meta.active_short_id.clone(),
            path: VLESS_XHTTP_PATH.to_string(),
            uuid: uuid.to_string(),
        },
    ))
}

/// A host the client can dial inside `host:port`: a bare IPv6 literal needs brackets, while a
/// name or an already bracketed literal stays as it is.
fn bracket_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn ss2022_transport(
    endpoint: &Endpoint,
    node: &Node,
    user_psk: &str,
) -> Result<(String, ClientProjectionTransport), ApiError> {
    let meta: Ss2022EndpointMeta =
        serde_json::from_value(endpoint.meta.clone()).map_err(|error| {
            ApiError::internal(format!("endpoint {} meta: {error}", endpoint.endpoint_id))
        })?;
    if meta.method != SS2022_METHOD_2022_BLAKE3_AES_128_GCM {
        return Ok((
            node.access_host.clone(),
            ClientProjectionTransport::Unsupported {
                reason: format!("ss2022 method {} is not served", meta.method),
            },
        ));
    }
    Ok((
        node.access_host.clone(),
        ClientProjectionTransport::Ss2022 {
            server_psk: meta.server_psk_b64,
            user_psk: user_psk.to_string(),
        },
    ))
}

fn hysteria2_transport(
    endpoint: &Endpoint,
    node: &Node,
    user_id: &str,
    password: &str,
) -> Result<(String, ClientProjectionTransport), ApiError> {
    let meta: Hysteria2EndpointMeta =
        serde_json::from_value(endpoint.meta.clone()).map_err(|error| {
            ApiError::internal(format!("endpoint {} meta: {error}", endpoint.endpoint_id))
        })?;
    // The client dials the advertised host when the node publishes one, exactly like the
    // Mihomo projection: SNI and the certificate stay on the access host.
    let host = meta
        .advertise_host
        .clone()
        .unwrap_or_else(|| node.access_host.clone());
    let Ok(pin) = crate::subscription::hysteria2_pin(&meta, endpoint) else {
        return Ok((
            host,
            ClientProjectionTransport::Unsupported {
                reason: "hysteria2 self-signed endpoint carries no certificate pin".to_string(),
            },
        ));
    };
    Ok((
        host,
        ClientProjectionTransport::Hysteria2 {
            server_name: node.access_host.clone(),
            auth: format!("{user_id}:{password}"),
            cert_pin_sha256: pin,
            obfs_password: meta.obfs_password.clone(),
        },
    ))
}

/// A content digest of the document. It answers "did the cluster move?" rather than "who
/// wrote last", so no revision counter enters Raft for it.
fn projection_generation(projection: &ClientProjection) -> Result<String, ApiError> {
    // Every field the client reads is part of the digest: endpoints alone would leave a
    // changed quota limit or policy invisible to a client comparing generations.
    let encoded = serde_json::to_vec(projection)
        .map_err(|error| ApiError::internal(format!("encode projection: {error}")))?;
    Ok(hex::encode(Sha256::digest(&encoded)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projection(quota_limit_bytes: u64) -> ClientProjection {
        ClientProjection {
            schema_version: PROJECTION_SCHEMA_VERSION,
            generation: String::new(),
            endpoints: Vec::new(),
            policy: ClientProjectionPolicy {
                interval_secs: SUGGESTED_REFRESH_SECS,
                preferred_selected: None,
                names: BTreeMap::new(),
            },
            quota: ClientProjectionQuota {
                read_only: true,
                usage_included: false,
                limits: vec![ClientProjectionQuotaLimit {
                    node_id: "node-1".to_string(),
                    quota_limit_bytes,
                    quota_reset: NodeQuotaReset::default(),
                }],
            },
            virtual_lans: None,
        }
    }

    #[test]
    fn generation_covers_the_quota_block() {
        let first = projection_generation(&projection(1 << 30)).unwrap();
        let second = projection_generation(&projection(2 << 30)).unwrap();
        assert_ne!(first, second);
    }
}
