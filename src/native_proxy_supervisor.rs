use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::PathBuf,
    sync::Mutex,
};

use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use uuid::Uuid;
use xp_proxy_core::{
    CONTROL_PROTOCOL_VERSION, FallbackSnapshot, ListenerSnapshot, MembershipRef, ProxySnapshot,
    RealitySnapshot, UserSnapshot, XmuxSnapshot,
    control::{ControlOperation, ControlRequest, ControlResponse, decode_frame, encode_frame},
};

#[derive(Clone)]
struct PublishedSnapshot {
    content_hash: [u8; 32],
    generation: u64,
}

/// Content hash of the last snapshot this XP process successfully activated.
static LAST_PUBLISHED: Mutex<Option<PublishedSnapshot>> = Mutex::new(None);
static GENERATION_LOCK: Mutex<()> = Mutex::new(());

#[path = "native_proxy_hysteria2.rs"]
mod hysteria2_snapshot;
pub(crate) use hysteria2_snapshot::TLS_ROOT as HYSTERIA2_TLS_ROOT;
#[path = "native_proxy_ss2022.rs"]
mod ss2022_snapshot;

/// Injectable bounds for one control-socket round trip.
const STATS_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub async fn publish_snapshot(
    socket: &std::path::Path,
    snapshot: ProxySnapshot,
) -> anyhow::Result<()> {
    let generation = snapshot.generation;
    let mut stream = UnixStream::connect(socket).await?;
    if snapshot.listeners.iter().any(|listener| {
        matches!(
            listener,
            ListenerSnapshot::VlessXhttp {
                reality_tls_target: Some(_),
                ..
            }
        )
    }) {
        let request_id = Uuid::new_v4().to_string();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send_request(
                &mut stream,
                ControlRequest {
                    protocol_version: CONTROL_PROTOCOL_VERSION,
                    request_id: request_id.clone(),
                    generation,
                    operation: ControlOperation::Status,
                },
            ),
        )
        .await??;
        if response.protocol_version != CONTROL_PROTOCOL_VERSION
            || response.request_id != request_id
            || response.error.is_some()
            || !response.reality_tls_fallback_v1
        {
            anyhow::bail!("native proxy does not support managed REALITY TLS fallback");
        }
    }
    let request = ControlRequest {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        request_id: Uuid::new_v4().to_string(),
        generation,
        operation: ControlOperation::Prepare { snapshot },
    };
    let request_id = request.request_id.clone();
    let response = send_request(&mut stream, request).await?;
    if response.request_id != request_id {
        anyhow::bail!("native proxy prepare response request_id mismatch");
    }
    if response.protocol_version != CONTROL_PROTOCOL_VERSION {
        anyhow::bail!("native proxy prepare returned unsupported protocol version");
    }
    if let Some(error) = response.error {
        anyhow::bail!("native proxy prepare failed: {error}");
    }
    let request = ControlRequest {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        request_id: Uuid::new_v4().to_string(),
        generation,
        operation: ControlOperation::Activate,
    };
    let request_id = request.request_id.clone();
    let response = send_request(&mut stream, request).await?;
    if response.request_id != request_id {
        anyhow::bail!("native proxy activate response request_id mismatch");
    }
    if response.protocol_version != CONTROL_PROTOCOL_VERSION {
        anyhow::bail!("native proxy activate returned unsupported protocol version");
    }
    if let Some(error) = response.error {
        anyhow::bail!("native proxy activate failed: {error}");
    }
    if response.generation != generation {
        anyhow::bail!(
            "native proxy activated generation {}, expected {generation}",
            response.generation
        );
    }
    Ok(())
}

const MANAGED_TLS_FALLBACK_REASON_LIMIT: usize = 512;

/// Startup-level availability of the local VLESS HTTPS canary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedTlsFallback {
    Ready(std::net::SocketAddr),
    Unavailable(String),
}

fn bounded_reason(reason: &str) -> String {
    let sanitized = reason
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>();
    if sanitized.len() <= MANAGED_TLS_FALLBACK_REASON_LIMIT {
        return sanitized;
    }
    let mut end = MANAGED_TLS_FALLBACK_REASON_LIMIT - '…'.len_utf8();
    while end > 0 && !sanitized.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &sanitized[..end])
}

/// Cluster Virtual LAN state projected into a Hub node's native snapshot.
#[derive(Debug, Clone, Copy, Default)]
pub struct VirtualLanSnapshotInput<'a> {
    pub cluster_id: &'a str,
    pub virtual_lans: &'a [crate::domain::VirtualLan],
    pub virtual_lan_peers: &'a [crate::domain::VirtualLanPeer],
}

fn build_virtual_lan_snapshots(
    local_node_id: &str,
    vlan_input: VirtualLanSnapshotInput<'_>,
    native_runtime_enabled: bool,
) -> Vec<xp_proxy_core::VirtualLanSnapshot> {
    if !native_runtime_enabled {
        return Vec::new();
    }
    let mut vlans: Vec<_> = vlan_input
        .virtual_lans
        .iter()
        .filter(|vlan| vlan.hub_node_id == local_node_id)
        .collect();
    vlans.sort_by(|a, b| a.vlan_id.cmp(&b.vlan_id));
    vlans
        .into_iter()
        .map(|vlan| {
            let mut peers: Vec<_> = vlan_input
                .virtual_lan_peers
                .iter()
                .filter(|peer| peer.vlan_id == vlan.vlan_id)
                .collect();
            peers.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
            xp_proxy_core::VirtualLanSnapshot {
                vlan_id: vlan.vlan_id.clone(),
                virtual_ipv4_cidr: vlan.virtual_ipv4_cidr.clone(),
                virtual_ipv6_cidr: vlan.virtual_ipv6_cidr.clone(),
                payload_mtu: vlan.payload_mtu,
                peers: peers
                    .into_iter()
                    .map(|peer| xp_proxy_core::VirtualLanPeerSnapshot {
                        peer_id: peer.peer_id.clone(),
                        user_id: peer.user_id.clone(),
                        public_key: peer.public_key.clone(),
                        virtual_ipv4: peer.virtual_ipv4.clone(),
                        virtual_ipv6: peer.virtual_ipv6.clone(),
                        exported_subnets: peer
                            .exported_subnets
                            .iter()
                            .map(|subnet| subnet.cidr.clone())
                            .collect(),
                    })
                    .collect(),
            }
        })
        .collect()
}

pub fn build_snapshot(
    local_node_id: &str,
    endpoints: &[crate::domain::Endpoint],
    users: &BTreeMap<String, crate::domain::User>,
    memberships: &[crate::state::NodeUserEndpointMembership],
    cluster_ca_key_pem: &str,
    canary: Option<&ManagedTlsFallback>,
    vlan_input: VirtualLanSnapshotInput<'_>,
) -> anyhow::Result<ProxySnapshot> {
    // One gate for the process-level native switch: publish and read must agree on it.
    build_snapshot_with_enabled(
        local_node_id,
        endpoints,
        users,
        memberships,
        cluster_ca_key_pem,
        canary,
        vlan_input,
        crate::ingress_runtime::native_enabled(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot_with_enabled(
    local_node_id: &str,
    endpoints: &[crate::domain::Endpoint],
    users: &BTreeMap<String, crate::domain::User>,
    memberships: &[crate::state::NodeUserEndpointMembership],
    cluster_ca_key_pem: &str,
    canary: Option<&ManagedTlsFallback>,
    vlan_input: VirtualLanSnapshotInput<'_>,
    native_runtime_enabled: bool,
) -> anyhow::Result<ProxySnapshot> {
    let mut listeners = Vec::new();
    let mut vless_endpoint_ids = BTreeSet::new();
    let mut ss2022_endpoint_ids = BTreeSet::new();
    let mut hysteria2_endpoint_ids = BTreeSet::new();
    let mut managed_tls_fallback_ready = true;
    let canary_bind = match canary {
        Some(ManagedTlsFallback::Ready(bind)) => Some(*bind),
        _ => None,
    };
    let canary_reason = match canary {
        Some(ManagedTlsFallback::Unavailable(reason)) => Some(bounded_reason(reason)),
        _ => None,
    };
    for endpoint in endpoints
        .iter()
        .filter(|endpoint| endpoint.node_id == local_node_id)
    {
        match endpoint.kind {
            crate::domain::EndpointKind::VlessRealityVisionTcp => {
                let meta: crate::protocol::VlessRealityVisionTcpEndpointMeta =
                    serde_json::from_value(endpoint.meta.clone())?;
                if !is_native_endpoint(endpoint, native_runtime_enabled)
                    || !matches!(
                        meta.transport,
                        crate::protocol::VlessRealityTransport::Xhttp
                    )
                {
                    continue;
                }
                let reality_tls_target = if meta.managed_default {
                    if let Some(target) = canary_bind
                        && (!target.ip().is_loopback()
                            || target.port() == 0
                            || target.port() == endpoint.port
                            || meta.reality.dest.parse::<std::net::SocketAddr>() != Ok(target))
                    {
                        anyhow::bail!(
                            "managed TLS fallback target does not match the local canary: {}",
                            endpoint.endpoint_id,
                        );
                    }
                    canary_bind
                } else {
                    None
                };
                if meta.managed_default && reality_tls_target.is_none() {
                    managed_tls_fallback_ready = false;
                }
                let fallbacks = meta
                    .canary_upstream
                    .iter()
                    .map(|fallback| FallbackSnapshot {
                        target: fallback.url.clone(),
                        authorities: meta.accepted_authorities.clone(),
                    })
                    .collect();
                let xmux = meta
                    .mihomo_xmux
                    .as_ref()
                    .map(xmux_snapshot)
                    .unwrap_or_default();
                listeners.push(ListenerSnapshot::VlessXhttp {
                    bind: format!("0.0.0.0:{}", endpoint.port),
                    endpoint_id: endpoint.endpoint_id.clone(),
                    path: crate::protocol::VLESS_XHTTP_PATH.to_string(),
                    reality_tls_target,
                    reality: RealitySnapshot {
                        dest: meta.reality.dest,
                        server_names: meta.reality.server_names,
                        short_ids: meta.short_ids,
                        private_key: meta.reality_keys.private_key,
                    },
                    xmux,
                    fallbacks,
                });
                vless_endpoint_ids.insert(endpoint.endpoint_id.clone());
            }
            crate::domain::EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
                // SS2022 on a native runtime is served by this data plane. On an Xray runtime
                // the same endpoint stays Xray-owned and must not appear here.
                if !is_native_endpoint(endpoint, native_runtime_enabled) {
                    continue;
                }
                listeners.push(ss2022_snapshot::build_listener(endpoint)?);
                ss2022_endpoint_ids.insert(endpoint.endpoint_id.clone());
            }
            crate::domain::EndpointKind::Hysteria2 => {
                if !is_native_endpoint(endpoint, native_runtime_enabled) {
                    continue;
                }
                listeners.push(hysteria2_snapshot::build_listener(endpoint)?);
                hysteria2_endpoint_ids.insert(endpoint.endpoint_id.clone());
            }
        }
    }
    // One user entry per user_id. Each credential is published only when a membership names a
    // listener of that protocol: a VLESS UUID is snapshot-wide authorization inside xp-proxy, so
    // handing one to an SS-only user would authorize that non-member on VLESS listeners.
    let mut snapshot_users: Vec<UserSnapshot> = Vec::new();
    let mut user_index = BTreeMap::<String, usize>::new();
    let mut snapshot_memberships = Vec::new();
    for membership in memberships.iter().filter(|membership| {
        membership.node_id == local_node_id
            && (vless_endpoint_ids.contains(&membership.endpoint_id)
                || ss2022_endpoint_ids.contains(&membership.endpoint_id)
                || hysteria2_endpoint_ids.contains(&membership.endpoint_id))
    }) {
        let Some(user) = users.get(&membership.user_id) else {
            continue;
        };
        let needs_vless_uuid = vless_endpoint_ids.contains(&membership.endpoint_id);
        let needs_ss2022_psk = ss2022_endpoint_ids.contains(&membership.endpoint_id);
        let needs_hysteria2_password = hysteria2_endpoint_ids.contains(&membership.endpoint_id);
        let index = *user_index
            .entry(membership.user_id.clone())
            .or_insert_with(|| {
                snapshot_users.push(UserSnapshot {
                    uuid: String::new(),
                    user_id: membership.user_id.clone(),
                    ss2022_psk_b64: None,
                    hysteria2_password: None,
                });
                snapshot_users.len() - 1
            });
        let entry = &mut snapshot_users[index];
        if needs_vless_uuid && entry.uuid.is_empty() {
            entry.uuid = crate::credentials::derive_vless_uuid(
                cluster_ca_key_pem,
                &user.user_id,
                user.credential_epoch,
            )?;
        }
        if needs_ss2022_psk && entry.ss2022_psk_b64.is_none() {
            entry.ss2022_psk_b64 = Some(crate::credentials::derive_ss2022_user_psk_b64(
                cluster_ca_key_pem,
                &user.user_id,
                user.credential_epoch,
            )?);
        }
        if needs_hysteria2_password && entry.hysteria2_password.is_none() {
            entry.hysteria2_password = Some(crate::credentials::derive_hysteria2_password(
                cluster_ca_key_pem,
                &user.user_id,
                user.credential_epoch,
            )?);
        }
        snapshot_memberships.push(MembershipRef {
            user_id: membership.user_id.clone(),
            endpoint_id: membership.endpoint_id.clone(),
        });
    }
    let virtual_lans =
        build_virtual_lan_snapshots(local_node_id, vlan_input, native_runtime_enabled);
    let snapshot = ProxySnapshot {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        generation: 1,
        listeners,
        users: snapshot_users,
        memberships: snapshot_memberships,
        managed_tls_fallback_ready: Some(managed_tls_fallback_ready),
        managed_tls_fallback_reason: if managed_tls_fallback_ready {
            None
        } else {
            // The reason is always published together with its `false` capability.
            Some(canary_reason.unwrap_or_else(|| "managed tls fallback is not ready".to_string()))
        },
        cluster_id: vlan_input.cluster_id.to_string(),
        node_id: local_node_id.to_string(),
        virtual_lans,
    };
    // Full validation: a snapshot that reaches the data plane must never be partially valid.
    snapshot.validate().map_err(|error| {
        anyhow::anyhow!(
            "native proxy snapshot for node {local_node_id} over endpoint(s) [{}] \
             is invalid: {error}",
            snapshot
                .listeners
                .iter()
                .map(ListenerSnapshot::endpoint_id)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    Ok(snapshot)
}

fn snapshot_content_hash(snapshot: &ProxySnapshot) -> [u8; 32] {
    let mut normalized = snapshot.clone();
    normalized.generation = 0;
    let bytes = serde_json::to_vec(&normalized).expect("native proxy snapshot serializes");
    Sha256::digest(bytes).into()
}

fn next_persistent_generation() -> anyhow::Result<u64> {
    let _guard = GENERATION_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("native proxy generation lock poisoned"))?;
    let data_dir = env::var_os("XP_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/xp/data"));
    let directory = data_dir.join("native-proxy");
    fs::create_dir_all(&directory)?;
    let path = directory.join("generation");
    let current = fs::read_to_string(&path)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let next = current
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("native proxy generation exhausted"))?;
    let temporary = directory.join("generation.tmp");
    fs::write(&temporary, format!("{next}\n"))?;
    fs::rename(&temporary, &path)?;
    Ok(next)
}

fn xmux_snapshot(config: &crate::protocol::MihomoXmuxConfig) -> XmuxSnapshot {
    fn upper_bound(value: &str) -> u32 {
        value
            .split('-')
            .next_back()
            .and_then(|part| part.parse::<u32>().ok())
            .unwrap_or(0)
    }

    XmuxSnapshot {
        max_connections: upper_bound(&config.max_connections).min(u16::MAX as u32) as u16,
        max_concurrency: upper_bound(&config.max_concurrency).min(u16::MAX as u32) as u16,
        c_max_reuse_times: upper_bound(&config.c_max_reuse_times),
        h_max_request_times: 0,
        h_max_reusable_secs: upper_bound(&config.h_max_reusable_secs),
        h_keep_alive_period: config.h_keep_alive_period,
    }
}

pub async fn publish_startup_snapshot(
    store: &tokio::sync::Mutex<crate::state::JsonSnapshotStore>,
    cluster_id: &str,
    local_node_id: &str,
    cluster_ca_key_pem: &str,
    canary: Option<&ManagedTlsFallback>,
) {
    let (endpoints, users, memberships, virtual_lans, virtual_lan_peers) = {
        let store_guard = store.lock().await;
        let users = store_guard
            .list_users()
            .into_iter()
            .map(|user| (user.user_id.clone(), user))
            .collect();
        let memberships: Vec<crate::state::NodeUserEndpointMembership> = store_guard
            .state()
            .node_user_endpoint_memberships
            .iter()
            .cloned()
            .collect();
        let memberships =
            crate::reconcile::effective_memberships_for_store(&store_guard, &memberships);
        (
            store_guard.list_endpoints(),
            users,
            memberships,
            store_guard.list_virtual_lans(),
            store_guard.list_virtual_lan_peers(),
        )
    };
    publish_reconciled_snapshot(
        local_node_id,
        &endpoints,
        &users,
        &memberships,
        cluster_ca_key_pem,
        canary,
        VirtualLanSnapshotInput {
            cluster_id,
            virtual_lans: &virtual_lans,
            virtual_lan_peers: &virtual_lan_peers,
        },
    )
    .await;
}

pub async fn publish_reconciled_snapshot(
    local_node_id: &str,
    endpoints: &[crate::domain::Endpoint],
    users: &BTreeMap<String, crate::domain::User>,
    memberships: &[crate::state::NodeUserEndpointMembership],
    cluster_ca_key_pem: &str,
    canary: Option<&ManagedTlsFallback>,
    vlan_input: VirtualLanSnapshotInput<'_>,
) {
    if !runtime_state_allows_proxy() {
        return;
    }
    let mut unserved_hysteria2 = Vec::new();
    for endpoint in endpoints
        .iter()
        .filter(|endpoint| endpoint.node_id == local_node_id)
        .filter(|endpoint| endpoint.kind == crate::domain::EndpointKind::Hysteria2)
    {
        if let Err(error) = hysteria2_snapshot::provision_certificate(endpoint) {
            tracing::warn!(
                %error,
                endpoint_id = %endpoint.endpoint_id,
                "hysteria2 certificate provisioning failed; the endpoint stays unserved"
            );
            unserved_hysteria2.push(endpoint.endpoint_id.clone());
        }
    }
    let servable_endpoints: Vec<_> = endpoints
        .iter()
        .filter(|endpoint| !unserved_hysteria2.contains(&endpoint.endpoint_id))
        .cloned()
        .collect();
    // One helper for both publish and read: a divergent default would silently make
    // XP write snapshots and sample counters on a path the packaged service never binds.
    let socket = crate::ingress_runtime::control_socket_path();
    match build_snapshot(
        local_node_id,
        &servable_endpoints,
        users,
        memberships,
        cluster_ca_key_pem,
        canary,
        vlan_input,
    ) {
        Ok(snapshot) => publish_if_changed(&socket, snapshot).await,
        Err(error) => {
            tracing::warn!(%error, "native proxy snapshot construction failed")
        }
    }
}

async fn publish_if_changed(socket: &std::path::Path, mut snapshot: ProxySnapshot) {
    let content_hash = snapshot_content_hash(&snapshot);
    let cached = LAST_PUBLISHED
        .lock()
        .expect("native proxy publication lock poisoned")
        .clone();
    if let Some(cached) = cached.filter(|cached| cached.content_hash == content_hash)
        && let Ok(response) = probe_status(socket).await
        && response.error.is_none()
        && response.generation == cached.generation
    {
        tracing::debug!(
            generation = cached.generation,
            "native proxy snapshot unchanged; skipping publication"
        );
        return;
    }
    let generation = match next_persistent_generation() {
        Ok(generation) => generation,
        Err(error) => {
            tracing::warn!(%error, "native proxy generation persistence failed");
            return;
        }
    };
    snapshot.generation = generation;
    if let Err(error) = publish_snapshot(socket, snapshot).await {
        tracing::warn!(
            %error,
            generation,
            socket = %socket.display(),
            "native proxy snapshot publication failed"
        );
    } else {
        *LAST_PUBLISHED
            .lock()
            .expect("native proxy publication lock poisoned") = Some(PublishedSnapshot {
            content_hash,
            generation,
        });
        tracing::info!(socket = %socket.display(), "native proxy snapshot published");
    }
}

/// Whether the native data plane owns `endpoint` on a node whose selected runtime is `selected`.
///
/// This is the single ownership predicate shared by snapshot build and Xray reconcile.
pub(crate) fn is_native_endpoint(endpoint: &crate::domain::Endpoint, selected: bool) -> bool {
    use crate::{
        domain::EndpointKind,
        protocol::{VlessIngressOwner, vless_ingress_owner},
    };
    match endpoint.kind {
        EndpointKind::VlessRealityVisionTcp => {
            vless_ingress_owner(&endpoint.meta) == VlessIngressOwner::Native
                || (selected
                    && endpoint
                        .meta
                        .get("transport")
                        .and_then(|value| value.as_str())
                        == Some("xhttp"))
        }
        // SS2022 has no per-endpoint owner override: the node's runtime decides.
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => selected,
        // Hysteria2 has no Xray implementation; only the native data plane can serve it.
        EndpointKind::Hysteria2 => selected,
    }
}

/// Whether the native data plane can serve this endpoint at all.
///
/// Traffic sampling and Proxy Snapshot construction share this predicate so a
/// membership is never counted from a plane that structurally cannot serve it.
pub(crate) fn serves_native_endpoint(
    endpoint: &crate::domain::Endpoint,
    native_selected: bool,
) -> bool {
    use crate::{domain::EndpointKind, protocol::VlessRealityTransport};
    if !is_native_endpoint(endpoint, native_selected) {
        return false;
    }
    match endpoint.kind {
        // VLESS is only native when its transport is the served XHTTP one.
        EndpointKind::VlessRealityVisionTcp => serde_json::from_value::<
            crate::protocol::VlessRealityVisionTcpEndpointMeta,
        >(endpoint.meta.clone())
        .is_ok_and(|meta| matches!(meta.transport, VlessRealityTransport::Xhttp)),
        // SS2022 has no transport dimension: ownership is the whole capability.
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => true,
        // Hysteria2 is native-only; an Xray runtime cannot serve it.
        EndpointKind::Hysteria2 => native_selected,
    }
}

pub(crate) fn runtime_state_allows_proxy() -> bool {
    crate::ingress_runtime::allows_native_proxy()
}

async fn send_request(
    stream: &mut UnixStream,
    request: ControlRequest,
) -> anyhow::Result<ControlResponse> {
    stream.write_all(&encode_frame(&request)?).await?;
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await?;
    let length = u32::from_be_bytes(header) as usize;
    if length > 16 * 1024 * 1024 {
        anyhow::bail!("native proxy control response is too large");
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await?;
    let mut frame = header.to_vec();
    frame.extend_from_slice(&body);
    decode_frame(&frame).map_err(anyhow::Error::msg)
}

/// Probes the native proxy control socket for its current generation state.
///
/// Rejects a response whose request id or protocol version does not match this build.
pub async fn probe_status(socket: &std::path::Path) -> anyhow::Result<ControlResponse> {
    let request_id = Uuid::new_v4().to_string();
    let response = tokio::time::timeout(STATS_REQUEST_TIMEOUT, async {
        let mut stream = UnixStream::connect(socket).await?;
        send_request(
            &mut stream,
            ControlRequest {
                protocol_version: CONTROL_PROTOCOL_VERSION,
                request_id: request_id.clone(),
                generation: 0,
                operation: ControlOperation::Status,
            },
        )
        .await
    })
    .await??;
    if response.request_id != request_id {
        anyhow::bail!("native proxy status response request_id mismatch");
    }
    if response.protocol_version != CONTROL_PROTOCOL_VERSION {
        anyhow::bail!("native proxy status returned unsupported protocol version");
    }
    Ok(response)
}

/// Reads per-membership traffic counters from the native proxy.
///
/// Returns `Err` with a [`crate::traffic_source::TrafficSampling`] describing why the
/// read was not possible: `unsupported` when the installed proxy cannot report
/// counters at all, `unavailable` when this particular read failed.
pub async fn read_membership_stats(
    socket: &std::path::Path,
) -> Result<Vec<xp_proxy_core::MembershipTrafficStats>, crate::traffic_source::TrafficSampling> {
    enum ReadError {
        Unsupported(&'static str),
        Unavailable(anyhow::Error),
    }

    use crate::traffic_source::{TrafficSampling, TrafficSource};

    let read = async {
        let mut stream = UnixStream::connect(socket)
            .await
            .map_err(|error| ReadError::Unavailable(error.into()))?;
        let status = send_request(
            &mut stream,
            ControlRequest {
                protocol_version: CONTROL_PROTOCOL_VERSION,
                request_id: Uuid::new_v4().to_string(),
                generation: 0,
                operation: ControlOperation::Status,
            },
        )
        .await
        .map_err(ReadError::Unavailable)?;
        if status.protocol_version != CONTROL_PROTOCOL_VERSION {
            return Err(ReadError::Unavailable(anyhow::anyhow!(
                "native proxy reported an unsupported protocol version"
            )));
        }
        if let Some(error) = status.error {
            return Err(ReadError::Unavailable(anyhow::anyhow!(
                "native proxy rejected the status request: {error}"
            )));
        }
        if !status.traffic_stats_v1 {
            // Not transient: this proxy cannot attribute traffic per membership for
            // its active generation, so retrying cannot help.
            return Err(ReadError::Unsupported(
                "installed xp-proxy does not report per-membership traffic counters",
            ));
        }
        let stats = send_request(
            &mut stream,
            ControlRequest {
                protocol_version: CONTROL_PROTOCOL_VERSION,
                request_id: Uuid::new_v4().to_string(),
                generation: 0,
                operation: ControlOperation::TrafficStats,
            },
        )
        .await
        .map_err(ReadError::Unavailable)?;
        if stats.protocol_version != CONTROL_PROTOCOL_VERSION {
            return Err(ReadError::Unavailable(anyhow::anyhow!(
                "native proxy reported an unsupported protocol version"
            )));
        }
        if let Some(error) = stats.error {
            return Err(ReadError::Unavailable(anyhow::anyhow!(
                "native proxy traffic stats failed: {error}"
            )));
        }
        Ok(stats.membership_stats)
    };
    match tokio::time::timeout(STATS_REQUEST_TIMEOUT, read).await {
        Ok(Ok(stats)) => Ok(stats),
        Ok(Err(ReadError::Unsupported(detail))) => {
            Err(TrafficSampling::unsupported(TrafficSource::XpProxy, detail))
        }
        Ok(Err(ReadError::Unavailable(error))) => Err(TrafficSampling::unavailable(
            TrafficSource::XpProxy,
            format!("native proxy traffic stats failed: {error}"),
        )),
        Err(_) => Err(TrafficSampling::unavailable(
            TrafficSource::XpProxy,
            "native proxy did not answer the traffic stats request in time".to_string(),
        )),
    }
}

#[cfg(test)]
#[path = "native_proxy_supervisor_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "native_proxy_virtual_lan_tests.rs"]
mod virtual_lan_tests;

/// Maps the startup canary outcome to the managed TLS fallback capability.
pub fn managed_tls_fallback(
    result: anyhow::Result<Option<std::thread::JoinHandle<()>>>,
    bind: std::net::SocketAddr,
) -> (
    crate::native_proxy_supervisor::ManagedTlsFallback,
    Option<std::thread::JoinHandle<()>>,
) {
    match result {
        Ok(Some(handle)) => (
            crate::native_proxy_supervisor::ManagedTlsFallback::Ready(bind),
            Some(handle),
        ),
        Ok(None) => (
            crate::native_proxy_supervisor::ManagedTlsFallback::Unavailable(
                "vless https canary disabled: access host is not configured".into(),
            ),
            None,
        ),
        Err(err) => (
            crate::native_proxy_supervisor::ManagedTlsFallback::Unavailable(format!(
                "vless https canary preparation failed: {err}"
            )),
            None,
        ),
    }
}

pub fn disabled_managed_tls_fallback() -> crate::native_proxy_supervisor::ManagedTlsFallback {
    crate::native_proxy_supervisor::ManagedTlsFallback::Unavailable(
        "vless https canary disabled for the current managed-default intent".into(),
    )
}
