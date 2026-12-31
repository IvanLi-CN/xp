use super::*;
#[test]
fn snapshot_validation_rejects_invalid_generation() {
    assert!(snapshot(0).validate().is_err());
}
#[test]
fn snapshot_written_by_an_older_xp_decodes_without_membership_identity() {
    // A snapshot without memberships must still decode and validate.
    let legacy = serde_json::json!({
        "protocol_version": CONTROL_PROTOCOL_VERSION,
        "generation": 7,
        "listeners": [{
            "protocol": "vless_xhttp",
            "bind": "0.0.0.0:443",
            "path": "/xp-xhttp",
            "reality": {
                "dest": "127.0.0.1:443",
                "server_names": ["example.test"],
                "short_ids": ["0123456789abcdef"],
                "private_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            }
        }],
        "users": [{ "uuid": uuid::Uuid::nil().to_string() }]
    });
    let snapshot: ProxySnapshot = serde_json::from_value(legacy).unwrap();
    snapshot.validate().unwrap();
    assert!(!snapshot.has_membership_identity());
    assert!(snapshot.listeners[0].endpoint_id().is_empty());
    assert!(snapshot.users[0].user_id.is_empty());
    assert!(snapshot.memberships.is_empty());
}
#[test]
fn snapshot_identity_must_be_internally_consistent() {
    let mut current = snapshot(1);
    vless_parts(&mut current.listeners[0])
        .0
        .push_str("endpoint-a");
    current.users[0].user_id = "user-a".into();
    current.memberships = vec![MembershipRef {
        user_id: "user-a".into(),
        endpoint_id: "endpoint-a".into(),
    }];
    assert!(current.validate().is_ok());
    assert!(current.has_membership_identity());

    let mut unknown_user = current.clone();
    unknown_user.memberships[0].user_id = "user-zz".into();
    assert!(unknown_user.validate().is_err());

    let mut unknown_endpoint = current.clone();
    unknown_endpoint.memberships[0].endpoint_id = "endpoint-zz".into();
    assert!(unknown_endpoint.validate().is_err());

    let mut duplicated = current.clone();
    duplicated.memberships.push(current.memberships[0].clone());
    assert!(duplicated.validate().is_err());
}
#[test]
fn membership_identity_is_false_when_a_user_has_no_identity() {
    let mut current = snapshot(1);
    vless_parts(&mut current.listeners[0])
        .0
        .push_str("endpoint-a");
    current.memberships = vec![MembershipRef {
        user_id: "user-a".into(),
        endpoint_id: "endpoint-a".into(),
    }];
    // users[0].user_id stays empty.
    assert!(!current.has_membership_identity());
}
#[test]
fn status_control_request_roundtrips_over_wire_format() {
    let request = ControlRequest {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        request_id: "status-test".into(),
        generation: 1,
        operation: ControlOperation::Status,
    };
    let decoded: ControlRequest = decode_frame(&encode_frame(&request).unwrap()).unwrap();
    assert_eq!(decoded, request);
}
#[test]
fn fallback_readiness_changes_only_when_generation_is_activated() {
    let manager = GenerationManager::new();
    let mut current = snapshot(1);
    current.managed_tls_fallback_ready = Some(true);
    manager.prepare(current).unwrap();
    assert_eq!(manager.active_managed_tls_fallback_ready(), None);
    manager.activate().unwrap();

    let mut replacement = snapshot(2);
    replacement.managed_tls_fallback_ready = Some(false);
    replacement.managed_tls_fallback_reason = Some("canary unavailable".into());
    manager.prepare(replacement).unwrap();
    assert_eq!(manager.active_managed_tls_fallback_ready(), Some(true));
    assert_eq!(manager.active_managed_tls_fallback_reason(), None);
    manager.activate().unwrap();
    assert_eq!(manager.active_managed_tls_fallback_ready(), Some(false));
    assert_eq!(
        manager.active_managed_tls_fallback_reason().as_deref(),
        Some("canary unavailable")
    );
    manager.rollback(2).unwrap();
    assert_eq!(manager.active_managed_tls_fallback_ready(), Some(true));
    assert_eq!(manager.active_managed_tls_fallback_reason(), None);
}
#[test]
fn fallback_reason_is_additive_for_previous_control_readers() {
    // Optional fields must stay additive: absent keys decode to none.
    let mut current = snapshot(3);
    current.managed_tls_fallback_ready = Some(false);
    current.managed_tls_fallback_reason = Some("canary unavailable".into());
    let wire = serde_json::to_value(&current).unwrap();
    assert!(wire.get("managed_tls_fallback_reason").is_some());
    let mut previous_wire = wire;
    previous_wire
        .as_object_mut()
        .unwrap()
        .remove("managed_tls_fallback_reason");
    let decoded: ProxySnapshot = serde_json::from_value(previous_wire).unwrap();
    assert_eq!(decoded.managed_tls_fallback_ready, Some(false));
    assert_eq!(decoded.managed_tls_fallback_reason, None);
    let response = ControlResponse {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        request_id: "status-test".into(),
        generation: 3,
        state: GenerationState::Active,
        error: None,
        metrics: None,
        reality_tls_fallback_v1: true,
        traffic_stats_v1: false,
        membership_stats: Vec::new(),
        managed_tls_fallback_ready: Some(false),
        managed_tls_fallback_reason: Some("canary unavailable".into()),
        self_test_skipped: Vec::new(),
    };
    let wire = serde_json::to_value(&response).unwrap();
    assert!(wire.get("managed_tls_fallback_reason").is_some());
}
fn vless_parts(
    listener: &mut ListenerSnapshot,
) -> (
    &mut String,
    &mut RealitySnapshot,
    &mut Option<std::net::SocketAddr>,
) {
    match listener {
        ListenerSnapshot::VlessXhttp {
            endpoint_id,
            reality,
            reality_tls_target,
            ..
        } => (endpoint_id, reality, reality_tls_target),
        ListenerSnapshot::Ss2022 { .. } | ListenerSnapshot::Hysteria2 { .. } => {
            panic!("expected VLESS listener")
        }
    }
}
const SS_PSK_B64: &str = "AAAAAAAAAAAAAAAAAAAAAA==";
fn ss_listener() -> ListenerSnapshot {
    ListenerSnapshot::Ss2022 {
        bind: "127.0.0.1:8443".into(),
        endpoint_id: "ss-endpoint".into(),
        method: METHOD_2022_BLAKE3_AES_128_GCM.into(),
        server_psk_b64: SS_PSK_B64.into(),
    }
}
fn ss_snapshot() -> ProxySnapshot {
    let mut snapshot = snapshot(1);
    snapshot.listeners = vec![ss_listener()];
    snapshot.users[0].user_id = "user-a".into();
    snapshot.users[0].ss2022_psk_b64 = Some(SS_PSK_B64.into());
    snapshot
}
fn snapshot(generation: u64) -> ProxySnapshot {
    ProxySnapshot {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        generation,
        managed_tls_fallback_ready: None,
        managed_tls_fallback_reason: None,
        cluster_id: String::new(),
        node_id: String::new(),
        virtual_lans: Vec::new(),
        listeners: vec![ListenerSnapshot::VlessXhttp {
            bind: "127.0.0.1:443".into(),
            endpoint_id: String::new(),
            path: "/xp-xhttp".into(),
            reality: RealitySnapshot {
                dest: "127.0.0.1:443".into(),
                server_names: vec!["example.test".into()],
                short_ids: vec!["0123456789abcdef".into()],
                private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            },
            xmux: XmuxSnapshot::default(),
            fallbacks: Vec::new(),
            reality_tls_target: None,
        }],
        users: vec![UserSnapshot {
            uuid: uuid::Uuid::nil().to_string(),
            user_id: String::new(),
            ss2022_psk_b64: None,
            hysteria2_password: None,
        }],
        memberships: Vec::new(),
    }
}
fn hysteria2_listener() -> ListenerSnapshot {
    ListenerSnapshot::Hysteria2 {
        bind: "127.0.0.1:8444".into(),
        endpoint_id: "hy2-endpoint".into(),
        cert_path: "/var/lib/xp-proxy/tls/hysteria2/hy2-endpoint/cert.pem".into(),
        key_path: "/var/lib/xp-proxy/tls/hysteria2/hy2-endpoint/key.pem".into(),
        cert_pin_sha256: Some("ab".repeat(32)),
        obfs_password: Some("obfs-secret".into()),
        bandwidth: None,
        congestion: Hysteria2CongestionSnapshot::Bbr,
        masquerade: Hysteria2MasqueradeSnapshot::NotFound,
        hop_range: Some(Hysteria2HopRangeSnapshot {
            start: 20000,
            end: 20010,
        }),
        udp_enabled: true,
        quic: Hysteria2QuicSnapshot::default(),
    }
}

fn hysteria2_snapshot() -> ProxySnapshot {
    let mut snapshot = snapshot(1);
    snapshot.listeners = vec![hysteria2_listener()];
    snapshot.users[0].user_id = "user-a".into();
    snapshot.users[0].uuid = String::new();
    snapshot.users[0].hysteria2_password = Some("password-a".into());
    snapshot.memberships = vec![MembershipRef {
        user_id: "user-a".into(),
        endpoint_id: "hy2-endpoint".into(),
    }];
    snapshot
}

#[test]
fn hysteria2_snapshot_requires_membership_and_user_password() {
    let current = hysteria2_snapshot();
    current.validate().expect("valid hysteria2 snapshot");

    let mut missing_password = current.clone();
    missing_password.users[0].hysteria2_password = None;
    assert!(missing_password.validate().is_err());

    let mut legacy = current.clone();
    legacy.memberships.clear();
    assert!(legacy.validate().is_err());

    let mut bind_only = current;
    bind_only.memberships.clear();
    bind_only.users.clear();
    bind_only
        .validate()
        .expect("zero-member Hysteria2 must bind");
}

#[test]
fn hysteria2_congestion_and_bandwidth_must_agree() {
    let mut brutal_without_bandwidth = hysteria2_snapshot();
    if let ListenerSnapshot::Hysteria2 { congestion, .. } =
        &mut brutal_without_bandwidth.listeners[0]
    {
        *congestion = Hysteria2CongestionSnapshot::Brutal;
    }
    assert!(brutal_without_bandwidth.validate().is_err());

    let mut bbr_with_bandwidth = hysteria2_snapshot();
    if let ListenerSnapshot::Hysteria2 { bandwidth, .. } = &mut bbr_with_bandwidth.listeners[0] {
        *bandwidth = Some(Hysteria2BandwidthSnapshot {
            up_mbps: 100,
            down_mbps: 50,
        });
    }
    assert!(bbr_with_bandwidth.validate().is_err());
}

#[test]
fn hysteria2_allows_a_tcp_listener_on_the_same_port_but_not_another_udp_listener() {
    let mut current = hysteria2_snapshot();
    current.listeners.push(ListenerSnapshot::VlessXhttp {
        bind: "127.0.0.1:8444".into(),
        endpoint_id: "vless-endpoint".into(),
        path: "/xp-xhttp".into(),
        reality: RealitySnapshot {
            dest: "127.0.0.1:8444".into(),
            server_names: vec!["example.test".into()],
            short_ids: vec!["0123456789abcdef".into()],
            private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        },
        xmux: XmuxSnapshot::default(),
        fallbacks: Vec::new(),
        reality_tls_target: None,
    });
    current.users[0].uuid = uuid::Uuid::nil().to_string();
    current.memberships.push(MembershipRef {
        user_id: "user-a".into(),
        endpoint_id: "vless-endpoint".into(),
    });
    current.validate().expect("TCP and UDP may share a port");

    let mut duplicate_udp = hysteria2_snapshot();
    let mut second = hysteria2_listener();
    if let ListenerSnapshot::Hysteria2 { endpoint_id, .. } = &mut second {
        *endpoint_id = "hy2-endpoint-2".into();
    }
    duplicate_udp.listeners.push(second);
    assert!(duplicate_udp.validate().is_err());
}

#[test]
fn hysteria2_rejects_invalid_pin_and_hop_range() {
    for url in ["http://", "https://", "unix://", "ftp://example.test"] {
        let mut invalid_proxy = hysteria2_snapshot();
        if let ListenerSnapshot::Hysteria2 { masquerade, .. } = &mut invalid_proxy.listeners[0] {
            *masquerade = Hysteria2MasqueradeSnapshot::Proxy { url: url.into() };
        }
        assert!(invalid_proxy.validate().is_err(), "accepted {url:?}");
    }

    for url in [
        "http://example.test",
        "https://example.test:8443/path",
        "unix:///var/run/hysteria.sock",
    ] {
        let mut valid_proxy = hysteria2_snapshot();
        if let ListenerSnapshot::Hysteria2 { masquerade, .. } = &mut valid_proxy.listeners[0] {
            *masquerade = Hysteria2MasqueradeSnapshot::Proxy { url: url.into() };
        }
        valid_proxy
            .validate()
            .unwrap_or_else(|error| panic!("rejected {url:?}: {error}"));
    }

    let mut bad_pin = hysteria2_snapshot();
    if let ListenerSnapshot::Hysteria2 {
        cert_pin_sha256, ..
    } = &mut bad_pin.listeners[0]
    {
        *cert_pin_sha256 = Some("not-a-pin".into());
    }
    assert!(bad_pin.validate().is_err());

    let mut bad_range = hysteria2_snapshot();
    if let ListenerSnapshot::Hysteria2 { hop_range, .. } = &mut bad_range.listeners[0] {
        *hop_range = Some(Hysteria2HopRangeSnapshot {
            start: 20100,
            end: 20000,
        });
    }
    assert!(bad_range.validate().is_err());
}

#[test]
fn managed_reality_target_requires_matching_nonconflicting_loopback() {
    for (dest, target, valid) in [
        ("127.0.0.1:39043", "127.0.0.1:39043", true),
        ("[::1]:39043", "[::1]:39043", true),
        ("0.0.0.0:39043", "0.0.0.0:39043", false),
        ("192.0.2.1:39043", "192.0.2.1:39043", false),
        ("127.0.0.1:443", "127.0.0.1:443", false),
        ("127.0.0.1:0", "127.0.0.1:0", false),
        ("127.0.0.1:39043", "127.0.0.1:39044", false),
    ] {
        let mut snapshot = snapshot(1);
        let (_, reality, reality_target) = vless_parts(&mut snapshot.listeners[0]);
        reality.dest = dest.into();
        *reality_target = Some(target.parse().unwrap());
        assert_eq!(snapshot.validate().is_ok(), valid, "{dest} -> {target}");
    }
}
#[test]
fn failed_prepare_preserves_active_generation() {
    let manager = GenerationManager::new();
    manager.prepare(snapshot(1)).unwrap();
    manager.activate().unwrap();
    assert!(manager.prepare(snapshot(1)).is_err());
    assert_eq!(manager.state(), (GenerationState::Active, Some(1)));
}
#[test]
fn rollback_restores_previous_generation_and_persists_it() {
    let directory = std::env::temp_dir().join(format!("xp-proxy-{}", uuid::Uuid::new_v4()));
    let path = directory.join("snapshot.json");
    let manager = GenerationManager::new_with_persistence(&path).unwrap();
    manager.prepare(snapshot(1)).unwrap();
    manager.activate().unwrap();
    manager.prepare(snapshot(2)).unwrap();
    manager.activate().unwrap();
    assert_eq!(manager.rollback(2).unwrap(), 1);
    assert_eq!(manager.state(), (GenerationState::Active, Some(1)));
    let restarted = GenerationManager::new_with_persistence(&path).unwrap();
    assert_eq!(restarted.last_successful_snapshot().unwrap().generation, 1);
    let _ = std::fs::remove_dir_all(directory);
}
#[test]
fn persistence_restores_diagnostics_without_reactivating_snapshot() {
    let directory = std::env::temp_dir().join(format!("xp-proxy-{}", uuid::Uuid::new_v4()));
    let path = directory.join("last-successful-snapshot.json");
    let manager = GenerationManager::new_with_persistence(&path).unwrap();
    assert!(manager.persisted_snapshot_warning().is_none());
    manager.prepare(snapshot(7)).unwrap();
    manager.activate().unwrap();
    assert_eq!(manager.state(), (GenerationState::Active, Some(7)));

    let restarted = GenerationManager::new_with_persistence(&path).unwrap();
    assert_eq!(restarted.state(), (GenerationState::Idle, None));
    assert_eq!(restarted.last_successful_snapshot().unwrap().generation, 7);
    assert!(restarted.persisted_snapshot_warning().is_none());
    let _ = std::fs::remove_dir_all(directory);
}

fn snapshot_file(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let directory = std::env::temp_dir().join(format!("xp-proxy-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("last-successful-snapshot.json");
    (directory, path)
}

/// A persisted snapshot written by the previous control protocol must not stop the
/// proxy: it starts idle, warns once, keeps the file for the next successful persist
/// and accepts a current generation afterwards.
#[test]
fn v2_persisted_snapshot_does_not_block_startup() {
    let (directory, path) = snapshot_file("v2-startup");
    let mut old = snapshot(4);
    old.protocol_version = 2;
    let old_wire = serde_json::to_vec(&old).unwrap();
    std::fs::write(&path, &old_wire).unwrap();

    let manager = GenerationManager::new_with_persistence(&path).unwrap();
    assert_eq!(manager.state(), (GenerationState::Idle, None));
    assert!(manager.active_snapshot().is_none());
    assert!(manager.prepared_snapshot().is_none());
    assert!(manager.last_successful_snapshot().is_none());
    let warning = manager
        .persisted_snapshot_warning()
        .expect("an ignored persisted snapshot must warn at startup");
    assert!(warning.contains("persisted snapshot ignored"), "{warning}");
    assert!(warning.len() <= 240 + 3, "{warning}");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        old_wire,
        "startup must leave the ignored file untouched"
    );

    manager.prepare(snapshot(5)).unwrap();
    assert_eq!(manager.activate().unwrap(), 5);
    let persisted: ProxySnapshot = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(persisted.generation, 5);
    assert_eq!(persisted.protocol_version, CONTROL_PROTOCOL_VERSION);
    let _ = std::fs::remove_dir_all(directory);
}

/// Corrupt diagnostic state is no more fatal than an outdated protocol version.
#[test]
fn corrupt_persisted_snapshot_does_not_block_startup() {
    let (directory, path) = snapshot_file("corrupt-startup");
    std::fs::write(&path, b"{not json").unwrap();

    let manager = GenerationManager::new_with_persistence(&path).unwrap();
    assert_eq!(manager.state(), (GenerationState::Idle, None));
    assert!(manager.last_successful_snapshot().is_none());
    let warning = manager
        .persisted_snapshot_warning()
        .expect("a corrupt persisted snapshot must warn at startup");
    assert!(warning.contains("decode persisted snapshot"), "{warning}");

    manager.prepare(snapshot(6)).unwrap();
    assert_eq!(manager.activate().unwrap(), 6);
    let _ = std::fs::remove_dir_all(directory);
}
#[test]
fn snapshot_validation_rejects_malformed_reality_key() {
    let mut invalid = snapshot(1);
    vless_parts(&mut invalid.listeners[0]).1.private_key = "key".into();
    assert!(invalid.validate().is_err());
}
#[test]
fn reality_snapshot_decodes_runtime_key_material() {
    let mut snapshot = snapshot(1);
    let reality = vless_parts(&mut snapshot.listeners[0]).1;
    assert_eq!(reality.private_key_bytes().unwrap(), [0; 32]);
    assert_eq!(
        reality.short_id_bytes().unwrap(),
        vec![[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]]
    );
}
#[test]
fn v3_listener_and_bind_validation() {
    snapshot(1).validate().unwrap();
    let mut old = snapshot(1);
    old.protocol_version = 4;
    assert!(old.validate().is_err());
    old.protocol_version = 2;
    assert!(old.validate().is_err());
    let mut duplicate = snapshot(1);
    duplicate.listeners.push(duplicate.listeners[0].clone());
    assert!(duplicate.validate().is_err());
    let ss = ss_snapshot();
    ss.validate().unwrap();
    let wire = serde_json::to_value(&ss).unwrap();
    let listener = &wire["listeners"][0];
    assert_eq!(listener["protocol"], "ss2022");
    for key in ["path", "reality", "xmux", "fallbacks", "reality_tls_target"] {
        assert!(listener.get(key).is_none(), "{key}");
    }
}
#[test]
fn ss_listener_rejects_bad_credentials_and_memberships() {
    let mut ss = ss_snapshot();
    ss.memberships = vec![MembershipRef {
        user_id: "user-a".into(),
        endpoint_id: "ss-endpoint".into(),
    }];
    ss.users[0].ss2022_psk_b64 = None;
    assert!(ss.validate().is_err());
    ss.users[0].ss2022_psk_b64 = Some(SS_PSK_B64.into());
    ss.validate().unwrap();
    ss.memberships[0].user_id = "ghost".into();
    assert!(ss.validate().is_err());
    let mut wrong_method = ss_snapshot();
    if let ListenerSnapshot::Ss2022 { method, .. } = &mut wrong_method.listeners[0] {
        *method = "2022-blake3-aes-256-gcm".into();
    }
    assert!(wrong_method.validate().is_err());
    let mut short_psk = ss_snapshot();
    if let ListenerSnapshot::Ss2022 { server_psk_b64, .. } = &mut short_psk.listeners[0] {
        *server_psk_b64 = "AAAA".into();
    }
    assert!(short_psk.validate().is_err());
}

#[test]
fn ss2022_member_needs_a_user_psk_but_no_vless_uuid() {
    let mut current = ss_snapshot();
    current.users[0].uuid = String::new();
    current.memberships = vec![MembershipRef {
        user_id: "user-a".into(),
        endpoint_id: "ss-endpoint".into(),
    }];
    assert!(current.validate().is_ok());

    let mut missing_psk = current.clone();
    missing_psk.users[0].ss2022_psk_b64 = None;
    assert!(missing_psk.validate().is_err());
}

#[test]
fn vless_membership_still_requires_a_parseable_uuid() {
    let mut current = ss_snapshot();
    current.users[0].uuid = String::new();
    let mut vless = snapshot(1);
    let (endpoint_id, _, _) = vless_parts(&mut vless.listeners[0]);
    endpoint_id.push_str("vless-endpoint");
    current.listeners.push(vless.listeners.remove(0));
    current.memberships = vec![
        MembershipRef {
            user_id: "user-a".into(),
            endpoint_id: "ss-endpoint".into(),
        },
        MembershipRef {
            user_id: "user-a".into(),
            endpoint_id: "vless-endpoint".into(),
        },
    ];
    let error = current.validate().expect_err("a VLESS member needs a UUID");
    assert!(error.contains("requires a user UUID"), "{error}");

    current.users[0].uuid = uuid::Uuid::nil().to_string();
    assert!(current.validate().is_ok());
}

#[test]
fn persisted_snapshot_warning_is_truncated_with_a_marker() {
    let warning = bounded_warning("x".repeat(500));
    assert!(warning.contains("..."), "missing marker: {warning}");
    assert!(
        warning.chars().count() <= PERSISTED_SNAPSHOT_WARNING_LIMIT + 3,
        "warning must stay bounded: {}",
        warning.chars().count()
    );
}
