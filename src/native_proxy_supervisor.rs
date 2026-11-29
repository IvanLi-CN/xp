use std::{collections::BTreeMap, env, fs, path::PathBuf, sync::Mutex};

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

static GENERATION_LOCK: Mutex<()> = Mutex::new(());

/// Injectable bounds for one control-socket round trip.
const STATS_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub async fn publish_snapshot(
    socket: &std::path::Path,
    snapshot: ProxySnapshot,
) -> anyhow::Result<()> {
    let generation = snapshot.generation;
    let mut stream = UnixStream::connect(socket).await?;
    if snapshot
        .listeners
        .iter()
        .any(|listener| listener.reality_tls_target.is_some())
    {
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

pub fn build_snapshot(
    local_node_id: &str,
    endpoints: &[crate::domain::Endpoint],
    users: &BTreeMap<String, crate::domain::User>,
    memberships: &[crate::state::NodeUserEndpointMembership],
    cluster_ca_key_pem: &str,
    canary: Option<&ManagedTlsFallback>,
) -> anyhow::Result<ProxySnapshot> {
    let mut listeners = Vec::new();
    let mut endpoint_ids = BTreeMap::new();
    let mut managed_tls_fallback_ready = true;
    let canary_bind = match canary {
        Some(ManagedTlsFallback::Ready(bind)) => Some(*bind),
        _ => None,
    };
    let canary_reason = match canary {
        Some(ManagedTlsFallback::Unavailable(reason)) => Some(bounded_reason(reason)),
        _ => None,
    };
    // One gate for the process-level native switch: publish and read must agree on it.
    let native_runtime_enabled = crate::ingress_runtime::native_enabled();
    for endpoint in endpoints
        .iter()
        .filter(|endpoint| endpoint.node_id == local_node_id)
    {
        if endpoint.kind != crate::domain::EndpointKind::VlessRealityVisionTcp {
            continue;
        }
        let meta: crate::protocol::VlessRealityVisionTcpEndpointMeta =
            serde_json::from_value(endpoint.meta.clone())?;
        if !serves_native_endpoint(endpoint, native_runtime_enabled) {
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
        listeners.push(ListenerSnapshot {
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
        endpoint_ids.insert(endpoint.endpoint_id.clone(), ());
    }
    let mut snapshot_users = Vec::new();
    let mut snapshot_memberships = Vec::new();
    for membership in memberships.iter().filter(|membership| {
        membership.node_id == local_node_id && endpoint_ids.contains_key(&membership.endpoint_id)
    }) {
        let Some(user) = users.get(&membership.user_id) else {
            continue;
        };
        let uuid = crate::credentials::derive_vless_uuid(
            cluster_ca_key_pem,
            &user.user_id,
            user.credential_epoch,
        )?;
        if !snapshot_users
            .iter()
            .any(|item: &UserSnapshot| item.uuid == uuid)
        {
            snapshot_users.push(UserSnapshot {
                uuid,
                user_id: membership.user_id.clone(),
            });
        }
        snapshot_memberships.push(MembershipRef {
            user_id: membership.user_id.clone(),
            endpoint_id: membership.endpoint_id.clone(),
        });
    }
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
    };
    snapshot
        .validate_reality_tls_targets()
        .map_err(anyhow::Error::msg)?;
    Ok(snapshot)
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

pub async fn publish_reconciled_snapshot(
    local_node_id: &str,
    endpoints: &[crate::domain::Endpoint],
    users: &BTreeMap<String, crate::domain::User>,
    memberships: &[crate::state::NodeUserEndpointMembership],
    cluster_ca_key_pem: &str,
    canary: Option<&ManagedTlsFallback>,
) {
    if !runtime_state_allows_proxy() {
        return;
    }
    // One helper for both publish and read: a divergent default would silently make
    // XP write snapshots and sample counters on a path the packaged service never binds.
    let socket = crate::ingress_runtime::control_socket_path();
    match build_snapshot(
        local_node_id,
        endpoints,
        users,
        memberships,
        cluster_ca_key_pem,
        canary,
    ) {
        Ok(mut snapshot) => {
            match next_persistent_generation() {
                Ok(generation) => snapshot.generation = generation,
                Err(error) => {
                    tracing::warn!(%error, "native proxy generation persistence failed");
                    return;
                }
            }
            if let Err(error) = publish_snapshot(&socket, snapshot).await {
                tracing::warn!(
                    %error,
                    socket = %socket.display(),
                    "native proxy snapshot publication failed"
                );
            } else {
                tracing::info!(socket = %socket.display(), "native proxy snapshot published");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "native proxy snapshot construction failed")
        }
    }
}

pub(crate) fn is_native_endpoint(endpoint: &crate::domain::Endpoint, selected: bool) -> bool {
    use crate::{
        domain::EndpointKind,
        protocol::{VlessIngressOwner, vless_ingress_owner},
    };
    endpoint.kind == EndpointKind::VlessRealityVisionTcp
        && (vless_ingress_owner(&endpoint.meta) == VlessIngressOwner::Native
            || (selected
                && endpoint
                    .meta
                    .get("transport")
                    .and_then(|value| value.as_str())
                    == Some("xhttp")))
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
    if endpoint.kind != EndpointKind::VlessRealityVisionTcp
        || !is_native_endpoint(endpoint, native_selected)
    {
        return false;
    }
    serde_json::from_value::<crate::protocol::VlessRealityVisionTcpEndpointMeta>(
        endpoint.meta.clone(),
    )
    .is_ok_and(|meta| matches!(meta.transport, VlessRealityTransport::Xhttp))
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
mod tests {
    use super::*;
    use crate::domain::{Endpoint, EndpointKind, User};
    use crate::state::NodeUserEndpointMembership;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;
    use tokio::net::UnixListener;
    use xp_proxy_core::control::{GenerationState, ProxySnapshot};

    #[tokio::test]
    async fn publishes_prepare_and_activate_over_control_socket() {
        let dir = tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            for expected in 0..2 {
                let mut header = [0u8; 4];
                stream.read_exact(&mut header).await.unwrap();
                let length = u32::from_be_bytes(header) as usize;
                let mut body = vec![0u8; length];
                stream.read_exact(&mut body).await.unwrap();
                let mut frame = header.to_vec();
                frame.extend_from_slice(&body);
                let request: ControlRequest = decode_frame(&frame).unwrap();
                assert_eq!(request.generation, 7);
                assert_eq!(request.protocol_version, CONTROL_PROTOCOL_VERSION);
                assert!(matches!(
                    (expected, request.operation),
                    (0, ControlOperation::Prepare { .. }) | (1, ControlOperation::Activate)
                ));
                let response = ControlResponse {
                    protocol_version: CONTROL_PROTOCOL_VERSION,
                    request_id: request.request_id,
                    generation: 7,
                    state: if expected == 0 {
                        GenerationState::Ready
                    } else {
                        GenerationState::Active
                    },
                    error: None,
                    metrics: None,
                    reality_tls_fallback_v1: false,
                    traffic_stats_v1: false,
                    membership_stats: Vec::new(),
                    managed_tls_fallback_ready: None,
                    managed_tls_fallback_reason: None,
                };
                stream
                    .write_all(&encode_frame(&response).unwrap())
                    .await
                    .unwrap();
            }
        });
        let snapshot: ProxySnapshot = serde_json::from_value(serde_json::json!({
            "protocol_version": CONTROL_PROTOCOL_VERSION,
            "generation": 7,
            "listeners": [{
                "bind": "127.0.0.1:0",
                "path": "/xp-xhttp",
                "reality": {
                    "dest": xp_test_fixtures::endpoint_reality()["dest"],
                    "server_names": xp_test_fixtures::endpoint_reality()["server_names"],
                    "short_ids": xp_test_fixtures::endpoint_short_ids(),
                    "private_key": xp_test_fixtures::endpoint_reality_keys()["private_key"]
                },
                "fallbacks": []
            }],
            "users": [{"uuid": xp_test_fixtures::primary_user_id()}]
        }))
        .unwrap();
        publish_snapshot(&socket, snapshot).await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn legacy_proxy_never_receives_the_new_snapshot() {
        let dir = tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let snapshot = managed_snapshot(Some(true), true).unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let size = stream.read_u32().await.unwrap();
            let mut frame = size.to_be_bytes().to_vec();
            frame.resize(frame.len() + size as usize, 0);
            stream.read_exact(&mut frame[4..]).await.unwrap();
            let request: ControlRequest = decode_frame(&frame).unwrap();
            assert!(matches!(request.operation, ControlOperation::Status));
            let response = serde_json::json!({
                "protocol_version": CONTROL_PROTOCOL_VERSION,
                "request_id": request.request_id,
                "generation": 12,
                "state": "active",
                "error": null,
            });
            stream
                .write_all(&encode_frame(&response).unwrap())
                .await
                .unwrap();
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        });
        let err = publish_snapshot(&socket, snapshot).await.unwrap_err();
        assert!(err.to_string().contains("does not support"));
        task.await.unwrap();
    }

    #[test]
    fn managed_tls_target_does_not_depend_on_canary_upstream() {
        let snapshot = managed_snapshot(Some(true), true).unwrap();
        assert_eq!(
            snapshot.listeners[0].reality_tls_target,
            Some(snapshot.listeners[0].reality.dest.parse().unwrap())
        );
        assert!(snapshot.listeners[0].fallbacks.is_empty());
        assert_eq!(snapshot.managed_tls_fallback_ready, Some(true));
        assert_eq!(snapshot.managed_tls_fallback_reason, None);
        let unavailable = managed_snapshot(None, true).unwrap();
        assert_eq!(unavailable.managed_tls_fallback_ready, Some(false));
        assert!(unavailable.managed_tls_fallback_reason.is_some());
        assert_eq!(
            managed_snapshot(None, false)
                .unwrap()
                .managed_tls_fallback_ready,
            Some(true)
        );
        assert!(
            managed_snapshot(Some(true), false).unwrap().listeners[0]
                .reality_tls_target
                .is_none()
        );
        assert!(
            managed_snapshot(None, true).unwrap().listeners[0]
                .reality_tls_target
                .is_none()
        );
    }

    #[test]
    fn unavailable_canary_reports_a_bounded_reason() {
        let snapshot = managed_snapshot_with_canary(
            Some(&ManagedTlsFallback::Unavailable(
                "cloudflare token missing".into(),
            )),
            true,
        )
        .unwrap();
        assert_eq!(snapshot.managed_tls_fallback_ready, Some(false));
        assert_eq!(
            snapshot.managed_tls_fallback_reason.as_deref(),
            Some("cloudflare token missing")
        );

        let snapshot = managed_snapshot_with_canary(
            Some(&ManagedTlsFallback::Unavailable("x".repeat(600))),
            true,
        )
        .unwrap();
        let truncated = snapshot.managed_tls_fallback_reason.unwrap();
        assert_eq!(truncated.len(), 512);
        assert!(truncated.ends_with('…'));

        let snapshot = managed_snapshot_with_canary(
            Some(&ManagedTlsFallback::Unavailable(
                "acme failed\nforged log line".into(),
            )),
            true,
        )
        .unwrap();
        assert_eq!(
            snapshot.managed_tls_fallback_reason.as_deref(),
            Some("acme failed forged log line")
        );
    }

    #[test]
    fn canary_outcome_maps_to_capability() {
        let bind = "127.0.0.1:39043".parse().unwrap();
        let handle = std::thread::spawn(|| {});
        assert_eq!(
            managed_tls_fallback(Ok(Some(handle)), bind).0,
            ManagedTlsFallback::Ready(bind)
        );
        assert_eq!(
            managed_tls_fallback(Ok(None), bind).0,
            ManagedTlsFallback::Unavailable(
                "vless https canary disabled: access host is not configured".into()
            )
        );
        assert!(matches!(
            managed_tls_fallback(Err(anyhow::anyhow!("acme down")), bind).0,
            ManagedTlsFallback::Unavailable(reason) if reason.contains("acme down")
        ));
    }

    #[test]
    fn managed_tls_target_mismatch_rejects_the_snapshot() {
        let error = managed_snapshot(Some(false), true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match the local canary")
        );
        assert!(
            managed_snapshot(Some(false), false).unwrap().listeners[0]
                .reality_tls_target
                .is_none()
        );
    }

    fn managed_snapshot(
        canary_matches_dest: Option<bool>,
        managed_default: bool,
    ) -> anyhow::Result<ProxySnapshot> {
        let reality = xp_test_fixtures::endpoint_reality();
        let canary = canary_matches_dest.map(|matches_dest| {
            let mut address: std::net::SocketAddr =
                reality["dest"].as_str().unwrap().parse().unwrap();
            if !matches_dest {
                address.set_port(address.port() ^ 1);
            }
            ManagedTlsFallback::Ready(address)
        });
        managed_snapshot_with_canary(canary.as_ref(), managed_default)
    }

    fn managed_snapshot_with_canary(
        canary: Option<&ManagedTlsFallback>,
        managed_default: bool,
    ) -> anyhow::Result<ProxySnapshot> {
        let reality = xp_test_fixtures::endpoint_reality();
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
            node_id: xp_test_fixtures::primary_node_id().into(),
            tag: xp_test_fixtures::primary_endpoint_tag().into(),
            kind: EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: serde_json::json!({
                "reality": reality,
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
                "transport": "xhttp",
                "ingress_owner": "native",
                "managed_default": managed_default
            }),
        };
        build_snapshot(
            &endpoint.node_id,
            std::slice::from_ref(&endpoint),
            &BTreeMap::new(),
            &[],
            "cluster-key",
            canary,
        )
    }

    #[test]
    fn builds_xhttp_snapshot_from_local_endpoint_membership() {
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
            node_id: xp_test_fixtures::primary_node_id().into(),
            tag: xp_test_fixtures::primary_endpoint_tag().into(),
            kind: EndpointKind::VlessRealityVisionTcp,
            port: 443,
            meta: serde_json::json!({
                "reality": xp_test_fixtures::endpoint_reality(),
                "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
                "short_ids": xp_test_fixtures::endpoint_short_ids(),
                "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
                "transport": "xhttp",
                "ingress_owner": "native",
                "canary_upstream": {"url": xp_test_fixtures::canary_http_loopback_url()},
                "accepted_authorities": [xp_test_fixtures::endpoint_authority_alias()]
                ,"mihomo_xmux": {
                    "max_connections": "2-4",
                    "max_concurrency": "0",
                    "c_max_reuse_times": "5-7",
                    "h_max_reusable_secs": "60-120",
                    "h_keep_alive_period": 30
                }
            }),
        };
        let user = User {
            user_id: xp_test_fixtures::primary_user_id().into(),
            display_name: "User".into(),
            subscription_token: xp_test_fixtures::token_fixture512().into(),
            credential_epoch: 3,
            priority_tier: Default::default(),
            quota_reset: Default::default(),
        };
        let users = BTreeMap::from([(user.user_id.clone(), user)]);
        let memberships = vec![NodeUserEndpointMembership {
            user_id: xp_test_fixtures::primary_user_id().into(),
            node_id: xp_test_fixtures::primary_node_id().into(),
            endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
        }];
        let snapshot = build_snapshot(
            xp_test_fixtures::primary_node_id(),
            &[endpoint],
            &users,
            &memberships,
            "cluster-key",
            None,
        )
        .unwrap();
        assert_eq!(snapshot.protocol_version, CONTROL_PROTOCOL_VERSION);
        assert_eq!(snapshot.listeners.len(), 1);
        assert_eq!(snapshot.listeners[0].bind, "0.0.0.0:443");
        assert_eq!(snapshot.listeners[0].path, "/xp-xhttp");
        assert_eq!(snapshot.listeners[0].xmux.max_connections, 4);
        assert_eq!(snapshot.listeners[0].xmux.c_max_reuse_times, 7);
        assert_eq!(snapshot.listeners[0].xmux.h_max_reusable_secs, 120);
        assert_eq!(snapshot.listeners[0].xmux.h_keep_alive_period, 30);
        assert_eq!(
            snapshot.listeners[0].fallbacks[0].target,
            xp_test_fixtures::canary_http_loopback_url()
        );
        assert_eq!(snapshot.users.len(), 1);
        assert!(uuid::Uuid::parse_str(&snapshot.users[0].uuid).is_ok());
        assert_eq!(
            snapshot.listeners[0].endpoint_id,
            xp_test_fixtures::primary_endpoint_id()
        );
        assert_eq!(
            snapshot.users[0].user_id,
            xp_test_fixtures::primary_user_id()
        );
        // Membership identity is what lets xp-proxy attribute counters; a snapshot
        // without it must never claim the traffic_stats capability.
        assert!(snapshot.has_membership_identity());
        assert_eq!(snapshot.memberships.len(), 1);
        assert_eq!(
            snapshot.memberships[0].endpoint_id,
            xp_test_fixtures::primary_endpoint_id()
        );
    }

    #[tokio::test]
    async fn reads_membership_stats_and_reports_unsupported_capability() {
        use xp_proxy_core::control::GenerationState;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("xp-proxy.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        // A proxy that predates per-membership counters still answers status.
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_frame(&mut stream).await;
            write_frame(
                &mut stream,
                &ControlResponse {
                    protocol_version: CONTROL_PROTOCOL_VERSION,
                    request_id: "status".into(),
                    generation: 1,
                    state: GenerationState::Active,
                    error: None,
                    metrics: None,
                    reality_tls_fallback_v1: false,
                    traffic_stats_v1: false,
                    membership_stats: Vec::new(),
                    managed_tls_fallback_ready: None,
                    managed_tls_fallback_reason: None,
                },
            )
            .await;
        });
        let sampling = read_membership_stats(&socket)
            .await
            .expect_err("a proxy without the capability cannot be read");
        proxy.await.unwrap();
        assert_eq!(
            sampling.state,
            crate::traffic_source::SamplingState::Unsupported
        );
        assert_eq!(
            sampling.source,
            crate::traffic_source::TrafficSource::XpProxy
        );
    }

    #[tokio::test]
    async fn reads_membership_stats_reports_unavailable_when_the_socket_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let sampling = read_membership_stats(&dir.path().join("missing.sock"))
            .await
            .expect_err("no socket means no sample");
        assert_eq!(
            sampling.state,
            crate::traffic_source::SamplingState::Unavailable
        );
    }

    #[tokio::test]
    async fn reads_membership_stats_from_a_capable_proxy() {
        use xp_proxy_core::MembershipTrafficStats;
        use xp_proxy_core::control::GenerationState;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("xp-proxy.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let stats = vec![MembershipTrafficStats {
            user_id: "user-a".into(),
            endpoint_id: "endpoint-a".into(),
            uplink_total: 11,
            downlink_total: 22,
        }];

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Status advertises the capability.
            read_frame(&mut stream).await;
            write_frame(
                &mut stream,
                &ControlResponse {
                    protocol_version: CONTROL_PROTOCOL_VERSION,
                    request_id: "status".into(),
                    generation: 1,
                    state: GenerationState::Active,
                    error: None,
                    metrics: None,
                    reality_tls_fallback_v1: false,
                    traffic_stats_v1: true,
                    membership_stats: Vec::new(),
                    managed_tls_fallback_ready: None,
                    managed_tls_fallback_reason: None,
                },
            )
            .await;
            // Then the stats request returns the counters.
            read_frame(&mut stream).await;
            write_frame(
                &mut stream,
                &ControlResponse {
                    protocol_version: CONTROL_PROTOCOL_VERSION,
                    request_id: "stats".into(),
                    generation: 1,
                    state: GenerationState::Active,
                    error: None,
                    metrics: None,
                    reality_tls_fallback_v1: false,
                    traffic_stats_v1: false,
                    membership_stats: stats,
                    managed_tls_fallback_ready: None,
                    managed_tls_fallback_reason: None,
                },
            )
            .await;
        });

        let read = read_membership_stats(&socket).await.expect("capable proxy");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].uplink_total, 11);
        assert_eq!(read[0].downlink_total, 22);
        server.await.unwrap();
    }

    async fn read_frame(stream: &mut UnixStream) -> ControlRequest {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
        stream.read_exact(&mut body).await.unwrap();
        let mut frame = header.to_vec();
        frame.extend_from_slice(&body);
        decode_frame(&frame).unwrap()
    }

    async fn write_frame(stream: &mut UnixStream, response: &ControlResponse) {
        stream
            .write_all(&encode_frame(response).unwrap())
            .await
            .unwrap();
    }
}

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
