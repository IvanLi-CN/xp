use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;
use crate::domain::{
    ExportedSubnet, ExportedSubnetSnatMode, VirtualLan, VirtualLanPeer, parse_exported_subnet_cidr,
    parse_virtual_ipv4_cidr, parse_virtual_ipv6_cidr, validate_peer_public_key, validate_vlan_id,
};

fn pk(fill: u8) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    URL_SAFE_NO_PAD.encode([fill; 32])
}

fn base_node() -> Node {
    Node {
        node_id: xp_test_fixtures::label_node_a().to_owned(),
        node_name: xp_test_fixtures::label_node_a().to_owned(),
        access_host: xp_test_fixtures::host_fixture513().to_owned(),
        api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    }
}

fn user_with(user_id: &str, token: &'static str) -> User {
    let mut user = User {
        user_id: user_id.to_string(),
        display_name: user_id.to_string(),
        subscription_token: xp_test_fixtures::token_fixture512().to_owned(),
        credential_epoch: 0,
        priority_tier: UserPriorityTier::P2,
        quota_reset: UserQuotaReset::default(),
    };
    user.subscription_token = token.to_string();
    user
}

fn hy2_endpoint(endpoint_id: &'static str, node_id: &'static str) -> Endpoint {
    let meta = json!({
        "tls_mode": "self_signed",
        "cert_pem": "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----",
        "cert_pin_sha256": "0123456789abcdef".repeat(4)
    });
    let mut endpoint = Endpoint {
        endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
        node_id: xp_test_fixtures::label_node_a().to_owned(),
        tag: xp_test_fixtures::primary_endpoint_tag().to_owned(),
        kind: EndpointKind::Hysteria2,
        port: 8443,
        meta,
    };
    endpoint.endpoint_id = endpoint_id.to_string();
    endpoint.node_id = node_id.to_string();
    endpoint
}

fn seeded_state() -> PersistedState {
    let mut state = PersistedState::empty();
    let node_a_id = xp_test_fixtures::label_node_a();
    let node_b_id = xp_test_fixtures::label_node_b();
    let node_a = base_node();
    let mut node_b = base_node();
    node_b.node_id = node_b_id.to_owned();
    node_b.node_name = node_b_id.to_owned();
    node_b.access_host = xp_test_fixtures::host_fixture516().to_owned();
    state.nodes.insert(node_a_id.into(), node_a);
    state.nodes.insert(node_b_id.into(), node_b);
    state.users.insert(
        "u-alice".into(),
        user_with("u-alice", xp_test_fixtures::token_fixture512()),
    );
    state.users.insert(
        "u-bob".into(),
        user_with("u-bob", xp_test_fixtures::token_fixture45()),
    );
    let ep_a = hy2_endpoint(xp_test_fixtures::label_endpoint1(), node_a_id);
    state
        .endpoints
        .insert(ep_a.endpoint_id.clone(), ep_a.clone());
    state
        .node_user_endpoint_memberships
        .insert(NodeUserEndpointMembership {
            node_id: xp_test_fixtures::label_node_a().to_owned(),
            user_id: "u-alice".into(),
            endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
        });
    state
        .node_user_endpoint_memberships
        .insert(NodeUserEndpointMembership {
            node_id: xp_test_fixtures::label_node_a().to_owned(),
            user_id: "u-bob".into(),
            endpoint_id: xp_test_fixtures::label_endpoint1().to_owned(),
        });
    state
}

fn make_vlan(vlan_id: &str, hub_node_id: &str, v4: Option<&str>, v6: Option<&str>) -> VirtualLan {
    VirtualLan {
        vlan_id: vlan_id.into(),
        name: vlan_id.into(),
        virtual_ipv4_cidr: v4.map(str::to_string),
        virtual_ipv6_cidr: v6.map(str::to_string),
        hub_node_id: hub_node_id.into(),
        payload_mtu: 1380,
    }
}

fn make_peer(
    peer_id: &str,
    vlan_id: &str,
    user_id: &str,
    public_key: String,
    exports: Vec<ExportedSubnet>,
) -> VirtualLanPeer {
    VirtualLanPeer {
        peer_id: peer_id.into(),
        vlan_id: vlan_id.into(),
        user_id: user_id.into(),
        public_key,
        name: peer_id.into(),
        virtual_ipv4: None,
        virtual_ipv6: None,
        exported_subnets: exports,
    }
}

#[test]
fn validates_vlan_ids_keys_and_cidrs() {
    assert!(validate_vlan_id("home-lan_1").is_ok());
    assert!(validate_vlan_id("Home").is_err());
    assert!(validate_vlan_id("").is_err());
    assert!(validate_peer_public_key(&pk(7)).is_ok());
    assert!(validate_peer_public_key("bad").is_err());
    assert!(parse_virtual_ipv4_cidr("100.64.10.0/29").is_ok());
    assert!(parse_virtual_ipv4_cidr("100.64.10.0/30").is_err());
    assert!(parse_virtual_ipv4_cidr("127.0.0.0/24").is_err());
    assert!(parse_virtual_ipv6_cidr("fd7a:115c:a1e0:10::/120").is_ok());
    assert!(parse_virtual_ipv6_cidr("fd7a:115c:a1e0:10::/121").is_err());
    assert!(parse_exported_subnet_cidr("0.0.0.0/0").is_err());
    assert!(parse_exported_subnet_cidr("::/0").is_err());
    assert!(parse_exported_subnet_cidr("192.168.31.0/24").is_ok());
}

#[test]
fn enforces_disjoint_pools_cross_vlan_exports_and_single_user_key_ownership() {
    let mut state = seeded_state();
    DesiredStateCommand::CreateVirtualLan {
        vlan: make_vlan("home", "node-a", Some("100.64.10.0/29"), None),
    }
    .apply(&mut state)
    .unwrap();

    // Cluster-wide disjoint virtual pools.
    let err = DesiredStateCommand::CreateVirtualLan {
        vlan: make_vlan("dup", "node-a", Some("100.64.10.0/28"), None),
    }
    .apply(&mut state)
    .unwrap_err();
    assert_eq!(err.to_string().contains("overlap"), true);
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((409, "virtual_cidr_overlap"))
    );

    // Second VLAN with disjoint pool may share the same exported subnet CIDR.
    DesiredStateCommand::CreateVirtualLan {
        vlan: make_vlan("office", "node-a", Some("100.64.20.0/29"), None),
    }
    .apply(&mut state)
    .unwrap();

    let export_192 = vec![ExportedSubnet {
        cidr: "192.168.31.0/24".into(),
        label: Some("lan".into()),
        snat_mode: ExportedSubnetSnatMode::Masquerade,
    }];
    let out = DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("p1", "home", "u-alice", pk(1), export_192.clone()),
    }
    .apply(&mut state)
    .unwrap();
    let DesiredStateApplyResult::VirtualLanPeerUpserted { peer: p1 } = out else {
        panic!("unexpected result");
    };
    assert_eq!(p1.virtual_ipv4.as_deref(), Some("100.64.10.1"));

    // Multi-user VLAN works, auto-allocating lowest unused host IP.
    let out = DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("p2", "home", "u-bob", pk(2), Vec::new()),
    }
    .apply(&mut state)
    .unwrap();
    let DesiredStateApplyResult::VirtualLanPeerUpserted { peer: p2 } = out else {
        panic!("unexpected result");
    };
    assert_eq!(p2.virtual_ipv4.as_deref(), Some("100.64.10.2"));

    // Intra-VLAN overlapping exported subnet rejected.
    let err = DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("p3", "home", "u-bob", pk(3), export_192.clone()),
    }
    .apply(&mut state)
    .unwrap_err();
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((409, "virtual_cidr_overlap"))
    );

    // Cross-VLAN overlapping exported subnet allowed.
    DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("p-office", "office", "u-alice", pk(1), export_192),
    }
    .apply(&mut state)
    .unwrap();

    // Cross-user key ownership rejected.
    let err = DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("p-steal", "office", "u-bob", pk(1), Vec::new()),
    }
    .apply(&mut state)
    .unwrap_err();
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((409, "peer_key_owned_by_other_user"))
    );

    // Subnet family mismatch rejected when IPv6 pool is absent.
    let err = DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer(
            "p-v6-miss",
            "home",
            "u-bob",
            pk(4),
            vec![ExportedSubnet {
                cidr: "fd00:1234::/64".into(),
                label: None,
                snat_mode: ExportedSubnetSnatMode::PreserveSource,
            }],
        ),
    }
    .apply(&mut state)
    .unwrap_err();
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((400, "subnet_family_mismatch"))
    );

    // Revoking key removes it across all VLANs; deleting user cascades remaining peers.
    let out = DesiredStateCommand::RevokeVirtualLanPeerKey {
        user_id: "u-alice".into(),
        public_key: pk(1),
    }
    .apply(&mut state)
    .unwrap();
    let DesiredStateApplyResult::VirtualLanPeerKeyRevoked { revoked_peer_ids } = out else {
        panic!("unexpected result");
    };
    assert_eq!(revoked_peer_ids, vec!["p-office", "p1"]);

    DesiredStateCommand::DeleteUser {
        user_id: "u-bob".into(),
    }
    .apply(&mut state)
    .unwrap();
    assert!(state.virtual_lan_peers.is_empty());
}

#[test]
fn patch_backfills_second_family_and_migrates_hub_reporting_missing_membership() {
    let mut state = seeded_state();
    DesiredStateCommand::CreateVirtualLan {
        vlan: make_vlan("home", "node-a", Some("100.64.10.0/29"), None),
    }
    .apply(&mut state)
    .unwrap();
    DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("peer-b", "home", "u-bob", pk(2), Vec::new()),
    }
    .apply(&mut state)
    .unwrap();
    DesiredStateCommand::CreateVirtualLanPeer {
        peer: make_peer("peer-a", "home", "u-alice", pk(1), Vec::new()),
    }
    .apply(&mut state)
    .unwrap();

    // Backfill IPv6 in peer_id asc order and migrate hub to node-b (no memberships there).
    let out = DesiredStateCommand::PatchVirtualLan {
        vlan_id: "home".into(),
        name: None,
        payload_mtu: None,
        hub_node_id: Some("node-b".into()),
        virtual_ipv4_cidr: None,
        virtual_ipv6_cidr: Some("fd7a:115c:a1e0:10::/120".into()),
    }
    .apply(&mut state)
    .unwrap();
    let DesiredStateApplyResult::VirtualLanPatched {
        peers_missing_hub_membership,
        ..
    } = out
    else {
        panic!("unexpected result");
    };
    assert_eq!(peers_missing_hub_membership, vec!["peer-a", "peer-b"]);
    assert_eq!(
        state.virtual_lan_peers["peer-a"].virtual_ipv6.as_deref(),
        Some("fd7a:115c:a1e0:10::1")
    );
    assert_eq!(
        state.virtual_lan_peers["peer-b"].virtual_ipv6.as_deref(),
        Some("fd7a:115c:a1e0:10::2")
    );

    // Post-admission membership loss does not block peer patching.
    DesiredStateCommand::PatchVirtualLanPeer {
        vlan_id: "home".into(),
        peer_id: "peer-a".into(),
        name: Some("alice-renamed".into()),
        virtual_ipv4: None,
        virtual_ipv6: None,
        exported_subnets: None,
    }
    .apply(&mut state)
    .unwrap();
    assert_eq!(state.virtual_lan_peers["peer-a"].name, "alice-renamed");

    // Shrinking or altering an already enabled CIDR is rejected.
    let err = DesiredStateCommand::PatchVirtualLan {
        vlan_id: "home".into(),
        name: None,
        payload_mtu: None,
        hub_node_id: None,
        virtual_ipv4_cidr: Some("100.64.11.0/29".into()),
        virtual_ipv6_cidr: None,
    }
    .apply(&mut state)
    .unwrap_err();
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((400, "invalid_request"))
    );
}

#[test]
fn remove_node_and_concurrent_hub_assignment_are_mutually_blocked() {
    let mut state = seeded_state();
    DesiredStateCommand::CreateVirtualLan {
        vlan: make_vlan("home", "node-a", Some("100.64.10.0/29"), None),
    }
    .apply(&mut state)
    .unwrap();

    let remove_node_a = MembershipOperation {
        operation_id: "op-a".into(),
        kind: MembershipOperationKind::RemoveNode,
        raft_node_id: 1,
        node_id: Some(xp_test_fixtures::label_node_a().to_owned()),
        expected_membership: "v1".into(),
        phase: MembershipOperationPhase::Prepared,
        legacy: false,
        remove_learner: false,
        delete_endpoints: true,
        expected_endpoint_ids: vec![xp_test_fixtures::label_endpoint1().to_owned()],
        expected_endpoint_tags: vec![xp_test_fixtures::primary_endpoint_tag().to_owned()],
        created_at: xp_test_fixtures::baseline_timestamp().to_owned(),
        next_retry_at: None,
        terminal_at: None,
        evidence: None,
    };

    // Blocked at BeginMembershipOperation BEFORE any Raft membership removal runs.
    let err = DesiredStateCommand::BeginMembershipOperation {
        operation: Box::new(remove_node_a),
        node: None,
        join_session: None,
    }
    .apply(&mut state)
    .unwrap_err();
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((409, "virtual_lan_hub_assigned"))
    );

    // DeleteNode defense-in-depth also blocks.
    let err = DesiredStateCommand::DeleteNode {
        node_id: xp_test_fixtures::label_node_a().to_owned(),
        delete_endpoints: true,
        expected_endpoint_ids: vec![xp_test_fixtures::label_endpoint1().to_owned()],
        join_session: None,
    }
    .apply(&mut state)
    .unwrap_err();
    let StoreError::Domain(domain_err) = err else {
        panic!("expected domain error");
    };
    assert_eq!(
        domain_err.structured_http_error(),
        Some((409, "virtual_lan_hub_assigned"))
    );

    // While node-b has an active RemoveNode operation, assigning it as Hub is blocked.
    let remove_node_b = MembershipOperation {
        operation_id: "op-b".into(),
        kind: MembershipOperationKind::RemoveNode,
        raft_node_id: 2,
        node_id: Some(xp_test_fixtures::label_node_b().to_owned()),
        expected_membership: "v1".into(),
        phase: MembershipOperationPhase::Prepared,
        legacy: false,
        remove_learner: false,
        delete_endpoints: false,
        expected_endpoint_ids: Vec::new(),
        expected_endpoint_tags: Vec::new(),
        created_at: xp_test_fixtures::baseline_timestamp().to_owned(),
        next_retry_at: None,
        terminal_at: None,
        evidence: None,
    };
    DesiredStateCommand::BeginMembershipOperation {
        operation: Box::new(remove_node_b),
        node: None,
        join_session: None,
    }
    .apply(&mut state)
    .unwrap();

    let err = DesiredStateCommand::PatchVirtualLan {
        vlan_id: "home".into(),
        name: None,
        payload_mtu: None,
        hub_node_id: Some("node-b".into()),
        virtual_ipv4_cidr: None,
        virtual_ipv6_cidr: None,
    }
    .apply(&mut state)
    .unwrap_err();
    assert!(matches!(
        err,
        StoreError::Domain(DomainError::NodeLifecycleOperationActive { ref node_id })
            if node_id == "node-b"
    ));

    // Legacy snapshot without virtual_lans deserializes cleanly.
    let decoded: PersistedState =
        serde_json::from_value(json!({"schema_version": SCHEMA_VERSION})).unwrap();
    assert!(decoded.virtual_lans.is_empty());
    assert!(decoded.virtual_lan_peers.is_empty());
}
