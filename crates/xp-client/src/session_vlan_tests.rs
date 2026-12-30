use super::*;

#[tokio::test]
async fn disconnect_preserves_active_virtual_lan_and_pull_headers_carry_peer_key() {
    use crate::packet_io::memory;
    use crate::vlan::VlanStatusKind;
    use crate::vlan::dial::{ResolvedHubEndpoint, VlanHubDialer};
    use crate::vlan::manager::{VlanManager, VlanManagerTiming};
    use std::future::Future;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;
    use xp_proxy_core::vlan_auth::{
        VlanAuthContext, generate_seed, public_key_from_seed, random_nonce, verify_auth_transcript,
    };
    use xp_proxy_core::vlan_wire::{
        ClientHello, FRAME_CLIENT_AUTH, FRAME_CLIENT_HELLO, FRAME_SERVER_CHALLENGE,
        FRAME_SERVER_READY, ServerReady, VLAN_HANDSHAKE_MAX_FRAME_LEN, decode_client_auth,
        read_vlan_frame, write_vlan_frame,
    };
    use xp_transport::{Flow, SocketProtector, VlanDialError};

    struct OkDialer {
        pubkey: [u8; 32],
    }

    impl VlanHubDialer for OkDialer {
        fn dial(
            &self,
            endpoint: &ResolvedHubEndpoint,
            vlan_id: &str,
            pipelined_hello: &[u8],
            _protector: Option<Arc<dyn SocketProtector>>,
            _dns_upstream: SocketAddr,
            _allow_system_fallback: bool,
        ) -> Pin<Box<dyn Future<Output = Result<Flow, VlanDialError>> + Send + '_>> {
            let ep_id = endpoint.endpoint_id.clone();
            let vlan_id = vlan_id.to_owned();
            let hello_bytes = pipelined_hello.to_vec();
            let pk = self.pubkey;
            Box::pin(async move {
                let (client_io, mut server_io) = tokio::io::duplex(32 * 1024);
                let mut cur = std::io::Cursor::new(hello_bytes);
                let frame = read_vlan_frame(&mut cur, VLAN_HANDSHAKE_MAX_FRAME_LEN)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(frame.frame_type, FRAME_CLIENT_HELLO);
                let hello = ClientHello::decode(&frame.payload).unwrap();
                let sn = random_nonce().unwrap();
                tokio::spawn(async move {
                    let _ =
                        write_vlan_frame(&mut server_io, FRAME_SERVER_CHALLENGE, 0, 0, &sn).await;
                    let auth = read_vlan_frame(&mut server_io, VLAN_HANDSHAKE_MAX_FRAME_LEN)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(auth.frame_type, FRAME_CLIENT_AUTH);
                    let sig = decode_client_auth(&auth.payload).unwrap();
                    let ctx = VlanAuthContext {
                        cluster_id: "c1",
                        hub_node_id: "n1",
                        endpoint_id: &ep_id,
                        vlan_id: &vlan_id,
                        user_id: "u1",
                        peer_public_key: &pk,
                        client_nonce: &hello.client_nonce,
                        server_nonce: &sn,
                    };
                    verify_auth_transcript(&ctx, &sig).unwrap();
                    let ready = ServerReady {
                        assigned_peer_slot_id: 1,
                        payload_mtu: 1380,
                        keepalive_secs: 25,
                    };
                    let _ =
                        write_vlan_frame(&mut server_io, FRAME_SERVER_READY, 0, 0, &ready.encode())
                            .await;
                    let _ = tokio::time::sleep(Duration::from_secs(5)).await;
                });
                Ok(Box::new(client_io) as Flow)
            })
        }
    }

    let dir = ScratchDir::new("vlan-disconnect");
    let mut session =
        ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft).unwrap();
    let seed = generate_seed().unwrap();
    let pubkey = public_key_from_seed(&seed).unwrap();
    let mgr = Arc::new(VlanManager::new(
        Arc::new(OkDialer { pubkey }),
        false,
        VlanManagerTiming::default(),
    ));
    session.set_vlan_manager_for_test(mgr.clone());
    session.set_vlan_peer_seed(seed);
    assert!(session.config().vlan_peer_private_key.is_none());
    let headers = session.pull_headers();
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "x-xp-client-peer-key" && v.len() == 43)
    );

    let proj = r#"{
      "schema_version": 1,
      "generation": "g-vlan",
      "endpoints": [{
        "id": "ep-hy2",
        "name": "hy2",
        "node_id": "n1",
        "address": "198.51.100.5:8443",
        "transport": {
          "kind": "hysteria2",
          "server_name": "edge.example.com",
          "auth": "u:p"
        }
      }],
      "policy": { "interval_secs": 3600 },
      "virtual_lans": [{
        "cluster_id": "c1",
        "user_id": "u1",
        "vlan_id": "home",
        "name": "Home",
        "virtual_ipv4_cidr": "100.64.10.0/24",
        "virtual_ipv6_cidr": null,
        "peer_id": "p1",
        "virtual_ipv4": "100.64.10.2",
        "virtual_ipv6": null,
        "hub_node_id": "n1",
        "hub_endpoint_ids": ["ep-hy2"],
        "exported_subnets": [],
        "remote_subnets": [],
        "payload_mtu": 1380
      }]
    }"#;
    session.import_text_or_url_offline(proj).await.unwrap();
    session.set_vlan_enabled("home", true).unwrap();
    let (_h, r) = memory::pair();
    session.attach_vlan_packet_io("home", r).unwrap();

    for _ in 0..100 {
        if session
            .vlan_statuses()
            .iter()
            .any(|s| s.vlan_id == "home" && s.status == VlanStatusKind::Connected)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.vlan_statuses()[0].status, VlanStatusKind::Connected);

    // Connecting and disconnecting ClientRuntime MUST NOT tear down the Virtual LAN.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port_addr = probe.local_addr().unwrap();
    drop(probe);
    session
        .update_ingress_prefs(|ingress| {
            ingress.mixed_listen = port_addr;
        })
        .unwrap();
    session.connect(None).await.unwrap();
    assert!(session.is_connected());
    session.disconnect().await;
    assert!(!session.is_connected());
    assert_eq!(session.vlan_statuses()[0].status, VlanStatusKind::Connected);
    mgr.shutdown().await;
}
