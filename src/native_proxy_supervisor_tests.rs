use super::*;
use crate::domain::{Endpoint, EndpointKind, User};
use crate::state::NodeUserEndpointMembership;
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;
use tokio::net::UnixListener;

#[test]
fn snapshot_content_hash_ignores_generation_and_tracks_content() {
    let base = ProxySnapshot {
        protocol_version: xp_proxy_core::CONTROL_PROTOCOL_VERSION,
        generation: 1,
        listeners: Vec::new(),
        users: Vec::new(),
        memberships: Vec::new(),
        managed_tls_fallback_ready: Some(true),
        managed_tls_fallback_reason: None,
        cluster_id: xp_test_fixtures::primary_cluster_id().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        virtual_lans: Vec::new(),
    };
    let mut newer = base.clone();
    newer.generation = 99;
    assert_eq!(snapshot_content_hash(&base), snapshot_content_hash(&newer));

    let mut changed = base.clone();
    changed.managed_tls_fallback_ready = Some(false);
    changed.managed_tls_fallback_reason = Some("unavailable".into());
    assert_ne!(
        snapshot_content_hash(&base),
        snapshot_content_hash(&changed)
    );
}

#[tokio::test]
async fn unchanged_snapshot_skips_publication_after_status_check() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("proxy.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        let length = u32::from_be_bytes(header) as usize;
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.unwrap();
        let mut frame = header.to_vec();
        frame.extend_from_slice(&body);
        let request: ControlRequest = decode_frame(&frame).unwrap();
        assert!(matches!(request.operation, ControlOperation::Status));
        let response = ControlResponse {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: request.request_id,
            generation: 7,
            state: GenerationState::Active,
            error: None,
            metrics: None,
            reality_tls_fallback_v1: false,
            traffic_stats_v1: false,
            membership_stats: Vec::new(),
            self_test_skipped: Vec::new(),
            managed_tls_fallback_ready: None,
            managed_tls_fallback_reason: None,
        };
        stream
            .write_all(&encode_frame(&response).unwrap())
            .await
            .unwrap();
        let mut extra = [0u8; 4];
        assert!(stream.read_exact(&mut extra).await.is_err());
    });

    let snapshot: ProxySnapshot = serde_json::from_value(serde_json::json!({
        "protocol_version": CONTROL_PROTOCOL_VERSION,
        "generation": 7,
        "listeners": [],
        "users": [],
        "memberships": []
    }))
    .unwrap();
    *LAST_PUBLISHED.lock().unwrap() = Some(PublishedSnapshot {
        content_hash: snapshot_content_hash(&snapshot),
        generation: 7,
    });
    publish_if_changed(&socket, snapshot).await;
    task.await.unwrap();
    *LAST_PUBLISHED.lock().unwrap() = None;
}
use xp_proxy_core::control::{GenerationState, ProxySnapshot};

fn vless_parts(
    listener: &ListenerSnapshot,
) -> (
    &str,
    &Option<std::net::SocketAddr>,
    &RealitySnapshot,
    &[FallbackSnapshot],
    &XmuxSnapshot,
) {
    match listener {
        ListenerSnapshot::VlessXhttp {
            path,
            reality_tls_target,
            reality,
            fallbacks,
            xmux,
            ..
        } => (path, reality_tls_target, reality, fallbacks, xmux),
        ListenerSnapshot::Ss2022 { .. } | ListenerSnapshot::Hysteria2 { .. } => {
            panic!("expected a VLESS listener")
        }
    }
}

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
                self_test_skipped: Vec::new(),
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
            "protocol": "vless_xhttp",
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
async fn probes_active_status_over_control_socket() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("proxy.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        let length = u32::from_be_bytes(header) as usize;
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.unwrap();
        let mut frame = header.to_vec();
        frame.extend_from_slice(&body);
        let request: ControlRequest = decode_frame(&frame).unwrap();
        assert!(matches!(request.operation, ControlOperation::Status));
        let response = ControlResponse {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: request.request_id,
            generation: 9,
            state: GenerationState::Active,
            error: None,
            metrics: None,
            reality_tls_fallback_v1: false,
            traffic_stats_v1: false,
            membership_stats: Vec::new(),
            self_test_skipped: Vec::new(),
            managed_tls_fallback_ready: None,
            managed_tls_fallback_reason: None,
        };
        stream
            .write_all(&encode_frame(&response).unwrap())
            .await
            .unwrap();
    });

    let response = probe_status(&socket).await.unwrap();
    assert_eq!(response.state, GenerationState::Active);
    assert_eq!(response.generation, 9);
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
    let (_, reality_tls_target, reality, fallbacks, _) = vless_parts(&snapshot.listeners[0]);
    assert_eq!(*reality_tls_target, Some(reality.dest.parse().unwrap()));
    assert!(fallbacks.is_empty());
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
    let unmanaged = managed_snapshot(Some(true), false).unwrap();
    assert!(vless_parts(&unmanaged.listeners[0]).1.is_none());
    let without_canary = managed_snapshot(None, true).unwrap();
    assert!(vless_parts(&without_canary.listeners[0]).1.is_none());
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
    let unmanaged = managed_snapshot(Some(false), false).unwrap();
    assert!(vless_parts(&unmanaged.listeners[0]).1.is_none());
}

fn managed_snapshot(
    canary_matches_dest: Option<bool>,
    managed_default: bool,
) -> anyhow::Result<ProxySnapshot> {
    let reality = xp_test_fixtures::endpoint_reality();
    let canary = canary_matches_dest.map(|matches_dest| {
        let mut address: std::net::SocketAddr = reality["dest"].as_str().unwrap().parse().unwrap();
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
        VirtualLanSnapshotInput::default(),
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
            "accepted_authorities": [
                xp_test_fixtures::endpoint_authority_alias(),
                "127.0.0.1:8080"
            ],
            "mihomo_xmux": {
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
        VirtualLanSnapshotInput::default(),
    )
    .unwrap();
    assert_eq!(snapshot.protocol_version, CONTROL_PROTOCOL_VERSION);
    assert_eq!(snapshot.listeners.len(), 1);
    let ListenerSnapshot::VlessXhttp {
        bind,
        endpoint_id,
        path,
        xmux,
        fallbacks,
        ..
    } = &snapshot.listeners[0]
    else {
        panic!("expected a VLESS listener");
    };
    assert_eq!(bind, "0.0.0.0:443");
    assert_eq!(path, "/xp-xhttp");
    assert_eq!(xmux.max_connections, 4);
    assert_eq!(xmux.c_max_reuse_times, 7);
    assert_eq!(xmux.h_max_reusable_secs, 120);
    assert_eq!(xmux.h_keep_alive_period, 30);
    assert_eq!(
        fallbacks[0].target,
        xp_test_fixtures::canary_http_loopback_url()
    );
    assert_eq!(snapshot.users.len(), 1);
    assert!(uuid::Uuid::parse_str(&snapshot.users[0].uuid).is_ok());
    assert_eq!(endpoint_id, xp_test_fixtures::primary_endpoint_id());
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

fn snapshot_user(user_id: &str, credential_epoch: u32) -> User {
    User {
        user_id: user_id.into(),
        display_name: "User".into(),
        subscription_token: xp_test_fixtures::token_fixture512().into(),
        credential_epoch,
        priority_tier: Default::default(),
        quota_reset: Default::default(),
    }
}

fn ss_endpoint(port: u16) -> Endpoint {
    Endpoint {
        endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        tag: xp_test_fixtures::primary_endpoint_tag().into(),
        kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
        port,
        meta: xp_test_fixtures::endpoint_ss_meta().clone(),
    }
}

fn vless_meta(owner: &str, transport: &str) -> serde_json::Value {
    serde_json::json!({
        "reality": xp_test_fixtures::endpoint_reality(),
        "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
        "short_ids": xp_test_fixtures::endpoint_short_ids(),
        "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
        "transport": transport,
        "ingress_owner": owner
    })
}

fn vless_xhttp_endpoint(owner: &str, port: u16) -> Endpoint {
    Endpoint {
        endpoint_id: xp_test_fixtures::secondary_endpoint_id().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        tag: xp_test_fixtures::secondary_endpoint_tag().into(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port,
        meta: vless_meta(owner, "xhttp"),
    }
}

fn vless_native_xhttp_endpoint(port: u16) -> Endpoint {
    Endpoint {
        endpoint_id: xp_test_fixtures::tertiary_endpoint_id().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        tag: xp_test_fixtures::tertiary_endpoint_tag().into(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port,
        meta: vless_meta("native", "xhttp"),
    }
}

fn vless_vision_endpoint(port: u16) -> Endpoint {
    Endpoint {
        endpoint_id: xp_test_fixtures::endpoint_id_fixture68().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        tag: xp_test_fixtures::endpoint_tag_fixture64().into(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port,
        meta: vless_meta("xray", "vision_tcp"),
    }
}

fn membership(user: &User, endpoint: &Endpoint) -> NodeUserEndpointMembership {
    NodeUserEndpointMembership {
        user_id: user.user_id.clone(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        endpoint_id: endpoint.endpoint_id.clone(),
    }
}

#[test]
fn builds_an_ss2022_listener_and_scopes_its_credentials() {
    let endpoint = ss_endpoint(8443);
    let user = snapshot_user(xp_test_fixtures::primary_user_id(), 3);
    let memberships = [membership(&user, &endpoint)];
    let users = BTreeMap::from([(user.user_id.clone(), user)]);
    let snapshot = build_snapshot_with_enabled(
        xp_test_fixtures::primary_node_id(),
        &[endpoint],
        &users,
        &memberships,
        "cluster-key",
        None,
        VirtualLanSnapshotInput::default(),
        true,
    )
    .unwrap();

    assert_eq!(snapshot.protocol_version, CONTROL_PROTOCOL_VERSION);
    assert_eq!(snapshot.listeners.len(), 1);
    let ListenerSnapshot::Ss2022 {
        bind,
        endpoint_id,
        method,
        server_psk_b64,
    } = &snapshot.listeners[0]
    else {
        panic!("an SS2022 endpoint must build an Ss2022 listener");
    };
    assert_eq!(bind, "0.0.0.0:8443");
    assert_eq!(endpoint_id, xp_test_fixtures::primary_endpoint_id());
    assert_eq!(method, "2022-blake3-aes-128-gcm");
    assert_eq!(server_psk_b64, xp_test_fixtures::endpoint_server_psk_b64());

    assert_eq!(snapshot.users.len(), 1);
    assert_eq!(
        snapshot.users[0].user_id,
        xp_test_fixtures::primary_user_id()
    );
    // An SS-only member must never carry a VLESS credential: VLESS authorization inside
    // xp-proxy is snapshot-wide.
    assert!(snapshot.users[0].uuid.is_empty());
    let expected_psk = crate::credentials::derive_ss2022_user_psk_b64(
        "cluster-key",
        xp_test_fixtures::primary_user_id(),
        3,
    )
    .unwrap();
    assert_eq!(
        snapshot.users[0].ss2022_psk_b64.as_deref(),
        Some(expected_psk.as_str())
    );
    assert!(snapshot.has_membership_identity());
    assert_eq!(snapshot.memberships.len(), 1);
    assert_eq!(
        snapshot.memberships[0].endpoint_id,
        xp_test_fixtures::primary_endpoint_id()
    );
}

#[test]
fn an_xray_runtime_builds_no_native_listener() {
    let ss = ss_endpoint(8443);
    let user = snapshot_user(xp_test_fixtures::primary_user_id(), 3);
    let memberships = [membership(&user, &ss)];
    let users = BTreeMap::from([(user.user_id.clone(), user)]);
    let snapshot = build_snapshot_with_enabled(
        xp_test_fixtures::primary_node_id(),
        &[ss],
        &users,
        &memberships,
        "cluster-key",
        None,
        VirtualLanSnapshotInput::default(),
        false,
    )
    .unwrap();
    assert!(snapshot.listeners.is_empty());
    assert!(snapshot.users.is_empty());
    assert!(snapshot.memberships.is_empty());
}

#[test]
fn one_user_entry_carries_only_the_credentials_its_memberships_need() {
    let vless = vless_xhttp_endpoint("native", 443);
    let ss = ss_endpoint(8443);
    let member_both = snapshot_user(xp_test_fixtures::primary_user_id(), 3);
    let member_ss_only = snapshot_user(xp_test_fixtures::secondary_user_id(), 5);
    let member_vless_only = snapshot_user(xp_test_fixtures::tertiary_user_id(), 7);
    let memberships = vec![
        membership(&member_both, &vless),
        membership(&member_both, &ss),
        membership(&member_ss_only, &ss),
        membership(&member_vless_only, &vless),
    ];
    let users = BTreeMap::from([
        (member_both.user_id.clone(), member_both),
        (member_ss_only.user_id.clone(), member_ss_only),
        (member_vless_only.user_id.clone(), member_vless_only),
    ]);
    let snapshot = build_snapshot_with_enabled(
        xp_test_fixtures::primary_node_id(),
        &[vless, ss],
        &users,
        &memberships,
        "cluster-key",
        None,
        VirtualLanSnapshotInput::default(),
        true,
    )
    .unwrap();

    assert_eq!(snapshot.users.len(), 3, "one entry per user_id");
    assert_eq!(snapshot.memberships.len(), 4);
    let both = snapshot
        .users
        .iter()
        .find(|user| user.user_id == xp_test_fixtures::primary_user_id())
        .unwrap();
    assert!(uuid::Uuid::parse_str(&both.uuid).is_ok());
    let both_psk = crate::credentials::derive_ss2022_user_psk_b64(
        "cluster-key",
        xp_test_fixtures::primary_user_id(),
        3,
    )
    .unwrap();
    assert_eq!(both.ss2022_psk_b64.as_deref(), Some(both_psk.as_str()));
    let ss_only = snapshot
        .users
        .iter()
        .find(|user| user.user_id == xp_test_fixtures::secondary_user_id())
        .unwrap();
    assert!(ss_only.uuid.is_empty());
    let ss_only_psk = crate::credentials::derive_ss2022_user_psk_b64(
        "cluster-key",
        xp_test_fixtures::secondary_user_id(),
        5,
    )
    .unwrap();
    assert_eq!(
        ss_only.ss2022_psk_b64.as_deref(),
        Some(ss_only_psk.as_str())
    );
    // Each user's PSK comes from that user's own credential epoch, never a shared constant.
    assert_ne!(both_psk, ss_only_psk);
    let vless_only = snapshot
        .users
        .iter()
        .find(|user| user.user_id == xp_test_fixtures::tertiary_user_id())
        .unwrap();
    assert!(uuid::Uuid::parse_str(&vless_only.uuid).is_ok());
    assert_eq!(vless_only.ss2022_psk_b64, None);
}

#[test]
fn ownership_matrix_drives_snapshot_build() {
    let vless_xhttp_xray = vless_xhttp_endpoint("xray", 443);
    let vless_xhttp_native = vless_native_xhttp_endpoint(444);
    let vless_vision = vless_vision_endpoint(445);
    let ss = ss_endpoint(8443);
    let endpoints = [&vless_xhttp_xray, &vless_xhttp_native, &vless_vision, &ss];
    for (selected, expected) in [
        (false, [false, true, false, false]),
        (true, [true, true, false, true]),
    ] {
        for (endpoint, native) in endpoints.iter().zip(expected) {
            assert_eq!(
                is_native_endpoint(endpoint, selected),
                native,
                "{} with selected={selected}",
                endpoint.endpoint_id
            );
        }
        let built = build_snapshot_with_enabled(
            xp_test_fixtures::primary_node_id(),
            &endpoints.iter().map(|e| (*e).clone()).collect::<Vec<_>>(),
            &BTreeMap::new(),
            &[],
            "cluster-key",
            None,
            VirtualLanSnapshotInput::default(),
            selected,
        )
        .unwrap();
        let built_ids = built
            .listeners
            .iter()
            .map(ListenerSnapshot::endpoint_id)
            .collect::<Vec<_>>();
        let expected_ids = endpoints
            .iter()
            .zip(expected)
            .filter(|(_, native)| *native)
            .map(|(endpoint, _)| endpoint.endpoint_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(built_ids, expected_ids);
    }
}

#[tokio::test]
async fn a_proxy_speaking_a_foreign_control_protocol_is_rejected() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("proxy.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
        stream.read_exact(&mut body).await.unwrap();
        let mut frame = header.to_vec();
        frame.extend_from_slice(&body);
        let request: ControlRequest = decode_frame(&frame).unwrap();
        let response = ControlResponse {
            protocol_version: CONTROL_PROTOCOL_VERSION - 1,
            request_id: request.request_id,
            generation: 0,
            state: GenerationState::Idle,
            error: None,
            metrics: None,
            reality_tls_fallback_v1: false,
            traffic_stats_v1: false,
            membership_stats: Vec::new(),
            self_test_skipped: Vec::new(),
            managed_tls_fallback_ready: None,
            managed_tls_fallback_reason: None,
        };
        stream
            .write_all(&encode_frame(&response).unwrap())
            .await
            .unwrap();
    });
    let error = publish_snapshot(&socket, managed_snapshot(None, false).unwrap())
        .await
        .unwrap_err();
    task.await.unwrap();
    assert!(
        error.to_string().contains("unsupported protocol version"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn a_proxy_rejects_a_snapshot_written_by_another_protocol_version() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("proxy.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let manager = xp_proxy_core::GenerationManager::new();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
        stream.read_exact(&mut body).await.unwrap();
        let mut frame = header.to_vec();
        frame.extend_from_slice(&body);
        let request: ControlRequest = decode_frame(&frame).unwrap();
        let error = match request.operation {
            ControlOperation::Prepare { snapshot } => manager.prepare(snapshot).err(),
            _ => Some("unexpected operation".into()),
        };
        let (state, generation) = manager.state();
        let response = ControlResponse {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: request.request_id,
            generation: generation.unwrap_or(request.generation),
            state,
            error,
            metrics: None,
            reality_tls_fallback_v1: false,
            traffic_stats_v1: false,
            membership_stats: Vec::new(),
            self_test_skipped: Vec::new(),
            managed_tls_fallback_ready: None,
            managed_tls_fallback_reason: None,
        };
        stream
            .write_all(&encode_frame(&response).unwrap())
            .await
            .unwrap();
    });
    let mut snapshot = managed_snapshot(None, false).unwrap();
    snapshot.protocol_version = CONTROL_PROTOCOL_VERSION - 1;
    let error = publish_snapshot(&socket, snapshot).await.unwrap_err();
    task.await.unwrap();
    assert!(
        error.to_string().contains(&format!(
            "unsupported snapshot protocol version: {}",
            CONTROL_PROTOCOL_VERSION - 1
        )),
        "unexpected error: {error}"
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
                self_test_skipped: Vec::new(),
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
                self_test_skipped: Vec::new(),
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
                self_test_skipped: Vec::new(),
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
