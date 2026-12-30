use super::*;
use crate::domain::{ExportedSubnet, ExportedSubnetSnatMode, VirtualLan, VirtualLanPeer};

#[test]
fn virtual_lans_publish_only_for_local_native_hub() {
    let seed = xp_proxy_core::vlan_auth::generate_seed().unwrap();
    let pk = xp_proxy_core::vlan_auth::public_key_from_seed(&seed).unwrap();
    let pk_b64 = xp_proxy_core::vlan_auth::encode_key_b64(&pk);
    let vlans = vec![
        VirtualLan {
            vlan_id: "home".into(),
            name: "Home".into(),
            virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
            virtual_ipv6_cidr: None,
            hub_node_id: xp_test_fixtures::primary_node_id().into(),
            payload_mtu: 1380,
        },
        VirtualLan {
            vlan_id: "remote".into(),
            name: "Remote".into(),
            virtual_ipv4_cidr: Some("100.64.20.0/24".into()),
            virtual_ipv6_cidr: None,
            hub_node_id: xp_test_fixtures::secondary_node_id().into(),
            payload_mtu: 1380,
        },
    ];
    let peers = vec![VirtualLanPeer {
        peer_id: "peer-1".into(),
        vlan_id: "home".into(),
        user_id: xp_test_fixtures::primary_user_id().into(),
        public_key: pk_b64.clone(),
        name: "Router".into(),
        virtual_ipv4: Some("100.64.10.1".into()),
        virtual_ipv6: None,
        exported_subnets: vec![ExportedSubnet {
            cidr: "192.168.31.0/24".into(),
            label: Some("Home LAN".into()),
            snat_mode: ExportedSubnetSnatMode::Masquerade,
        }],
    }];
    let input = VirtualLanSnapshotInput {
        cluster_id: xp_test_fixtures::primary_cluster_id(),
        virtual_lans: &vlans,
        virtual_lan_peers: &peers,
    };
    let native = build_snapshot_with_enabled(
        xp_test_fixtures::primary_node_id(),
        &[],
        &BTreeMap::new(),
        &[],
        "cluster-key",
        None,
        input,
        true,
    )
    .unwrap();
    assert_eq!(native.cluster_id, xp_test_fixtures::primary_cluster_id());
    assert_eq!(native.node_id, xp_test_fixtures::primary_node_id());
    assert_eq!(native.virtual_lans.len(), 1);
    assert_eq!(native.virtual_lans[0].vlan_id, "home");
    assert_eq!(native.virtual_lans[0].peers[0].public_key, pk_b64);
    assert_eq!(
        native.virtual_lans[0].peers[0].exported_subnets,
        vec!["192.168.31.0/24".to_string()]
    );

    let xray = build_snapshot_with_enabled(
        xp_test_fixtures::primary_node_id(),
        &[],
        &BTreeMap::new(),
        &[],
        "cluster-key",
        None,
        input,
        false,
    )
    .unwrap();
    assert!(xray.virtual_lans.is_empty());
}
