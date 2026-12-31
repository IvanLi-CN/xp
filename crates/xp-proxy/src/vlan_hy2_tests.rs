//! End-to-end Hysteria2 `0x402` Virtual LAN tests.

use sha2::{Digest, Sha256};
use xp_proxy_core::{
    control::{Hysteria2MasqueradeSnapshot, Hysteria2QuicSnapshot},
    hysteria2::{Client, ClientConfig},
};

use super::*;

const EP_HY2: &str = "ep-hy2";

async fn handshake_hy2(
    client: &Client,
    user_id: &str,
    vlan_id: &str,
    key: &PeerKey,
) -> Result<(xp_proxy_core::hysteria2::Hysteria2TcpStream, ServerReady), String> {
    let mut stream = client
        .open_vlan_stream(vlan_id)
        .await
        .map_err(|error| error.to_string())?;
    let cn = random_nonce().unwrap();
    stream
        .write_all(&hello_bytes(vlan_id, key, cn))
        .await
        .map_err(|error| error.to_string())?;
    let chal = read_vlan_frame(&mut stream, 1024)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "eof before challenge".to_string())?;
    if chal.frame_type == FRAME_ERROR_CLOSE {
        return Err(decode_error_close(&chal.payload).unwrap());
    }
    assert_eq!(chal.frame_type, FRAME_SERVER_CHALLENGE);
    let sn = decode_server_challenge(&chal.payload).unwrap();
    let sig = make_auth_sig(EP_HY2, vlan_id, user_id, key, &key.seed, cn, sn);
    let auth = encode_vlan_frame(FRAME_CLIENT_AUTH, 0, 0, &sig).unwrap();
    stream
        .write_all(&auth)
        .await
        .map_err(|error| error.to_string())?;
    let ready = read_vlan_frame(&mut stream, 1024)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "eof before ready".to_string())?;
    if ready.frame_type == FRAME_ERROR_CLOSE {
        return Err(decode_error_close(&ready.payload).unwrap());
    }
    assert_eq!(ready.frame_type, FRAME_SERVER_READY);
    Ok((stream, ServerReady::decode(&ready.payload).unwrap()))
}

#[tokio::test]
async fn hysteria2_vlan_pre_auth_cap_post_auth_burst_relay_and_rebind() {
    timeout(Duration::from_secs(15), async {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let dir = tempfile_dir("hy2-vlan");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, certified.cert.pem()).unwrap();
        std::fs::write(&key_path, certified.signing_key.serialize_pem()).unwrap();
        let pin = hex::encode(Sha256::digest(certified.cert.der()));

        let port_probe = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bind = port_probe.local_addr().unwrap();
        drop(port_probe);

        let ka = PeerKey::generate();
        let kb = PeerKey::generate();
        let hy2_snapshot = |generation: u64, include_b_membership: bool, include_a_peer: bool| {
            let mut memberships = vec![MembershipRef {
                user_id: "user-a".into(),
                endpoint_id: EP_HY2.into(),
            }];
            if include_b_membership {
                memberships.push(MembershipRef {
                    user_id: "user-b".into(),
                    endpoint_id: EP_HY2.into(),
                });
            }
            let mut peers = vec![peer_snap("pb", "user-b", &kb, "100.64.10.2", "fd00:10::2")];
            if include_a_peer {
                peers.insert(
                    0,
                    peer_snap("pa", "user-a", &ka, "100.64.10.1", "fd00:10::1"),
                );
            }
            ProxySnapshot {
                protocol_version: CONTROL_PROTOCOL_VERSION,
                generation,
                listeners: vec![ListenerSnapshot::Hysteria2 {
                    bind: bind.to_string(),
                    endpoint_id: EP_HY2.into(),
                    cert_path: cert_path.to_string_lossy().into_owned(),
                    key_path: key_path.to_string_lossy().into_owned(),
                    cert_pin_sha256: Some(pin.clone()),
                    obfs_password: None,
                    bandwidth: None,
                    congestion: Default::default(),
                    masquerade: Hysteria2MasqueradeSnapshot::NotFound,
                    hop_range: None,
                    udp_enabled: true,
                    quic: Hysteria2QuicSnapshot::default(),
                }],
                users: vec![
                    user_snap(Uuid::new_v4(), "user-a", Some("pw-a")),
                    user_snap(Uuid::new_v4(), "user-b", Some("pw-b")),
                ],
                memberships,
                managed_tls_fallback_ready: None,
                managed_tls_fallback_reason: None,
                cluster_id: CLUSTER_ID.into(),
                node_id: HUB_NODE_ID.into(),
                virtual_lans: vec![VirtualLanSnapshot {
                    vlan_id: VLAN_A.into(),
                    virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
                    virtual_ipv6_cidr: Some("fd00:10::/64".into()),
                    payload_mtu: 1380,
                    peers,
                }],
            }
        };

        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(TrafficContext::fresh());
        let vlan_hub = Arc::new(VlanHubRegistry::new());
        manager.prepare(hy2_snapshot(1, true, true)).unwrap();
        activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
            .await
            .unwrap();

        // Pre-/auth cap: open 6 raw 0x402 streams before POST /auth -> at most 4 succeed,
        // while the excess streams are reset immediately.
        let tls = hy2_pin_tls(&pin);
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
        let mut quic_cfg = quinn::ClientConfig::new(Arc::new(crypto));
        quic_cfg.transport_config(Arc::new(quinn::TransportConfig::default()));
        let mut endpoint = quinn::Endpoint::client((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        endpoint.set_default_client_config(quic_cfg);
        let conn = endpoint.connect(bind, "localhost").unwrap().await.unwrap();
        let (mut h3, mut send_req) = h3::client::new(h3_quinn::Connection::new(conn.clone()))
            .await
            .unwrap();
        let h3_driver = tokio::spawn(async move {
            let _ = h3.wait_idle().await;
        });
        let mut pre_streams = Vec::new();
        for _ in 0..6 {
            let (mut send, recv) = conn.open_bi().await.unwrap();
            let prefix = xp_proxy_core::hysteria2::encode_vlan_stream_header(VLAN_A).unwrap();
            send.write_all(&prefix).await.unwrap();
            pre_streams.push((send, recv));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let auth_req = Request::builder()
            .method("POST")
            .uri("https://hysteria/auth")
            .header("hysteria-auth", "user-a:pw-a")
            .body(())
            .unwrap();
        let mut auth_stream = send_req.send_request(auth_req).await.unwrap();
        auth_stream.finish().await.unwrap();
        let auth_resp = auth_stream.recv_response().await.unwrap();
        assert_eq!(auth_resp.status().as_u16(), 233);
        let mut accepted_pre = 0usize;
        let mut reset_pre = 0usize;
        for (mut send, mut recv) in pre_streams {
            let cn = random_nonce().unwrap();
            if send.write_all(&hello_bytes(VLAN_A, &ka, cn)).await.is_ok() {
                match timeout(Duration::from_secs(2), read_vlan_frame(&mut recv, 1024)).await {
                    Ok(Ok(Some(frame))) if frame.frame_type == FRAME_SERVER_CHALLENGE => {
                        accepted_pre += 1;
                    }
                    _ => reset_pre += 1,
                }
            } else {
                reset_pre += 1;
            }
        }
        assert!(
            (1..=4).contains(&accepted_pre),
            "accepted_pre={accepted_pre}"
        );
        assert!(reset_pre >= 2, "reset_pre={reset_pre}");
        h3_driver.abort();
        conn.close(0u32.into(), b"done");

        // Post-/auth 16-stream burst & real L3 relay + payload accounting.
        let cfg = || ClientConfig {
            server: bind,
            server_name: "localhost".into(),
            cert_pin_sha256: Some(pin.clone()),
            allow_insecure: false,
            self_test: false,
            obfs_password: None,
        };
        let client_a = Client::connect(cfg(), "user-a:pw-a").await.unwrap();
        let client_b = Client::connect(cfg(), "user-b:pw-b").await.unwrap();
        let mut burst = Vec::new();
        for _ in 0..16 {
            let mut s = client_a.open_vlan_stream(VLAN_A).await.unwrap();
            let cn = random_nonce().unwrap();
            s.write_all(&hello_bytes(VLAN_A, &ka, cn)).await.unwrap();
            burst.push(s);
        }
        for mut s in burst {
            let chal = timeout(Duration::from_secs(2), read_vlan_frame(&mut s, 1024))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(chal.frame_type, FRAME_SERVER_CHALLENGE);
            s.shutdown().await.unwrap();
            assert!(
                timeout(Duration::from_secs(2), read_vlan_frame(&mut s, 1024))
                    .await
                    .unwrap()
                    .unwrap()
                    .is_none()
            );
        }
        let (mut sa, _) = handshake_hy2(&client_a, "user-a", VLAN_A, &ka)
            .await
            .unwrap();
        let (mut sb, _) = handshake_hy2(&client_b, "user-b", VLAN_A, &kb)
            .await
            .unwrap();
        let v6 = ipv6_packet(
            "fd00:10::1".parse().unwrap(),
            "fd00:10::2".parse().unwrap(),
            1380,
        );
        let frame = encode_vlan_frame(FRAME_L3_PACKET, 0, 0, &v6).unwrap();
        sa.write_all(&frame).await.unwrap();
        let recv_v6 = read_vlan_frame(&mut sb, 1380).await.unwrap().unwrap();
        assert_eq!(recv_v6.payload.as_ref(), v6.as_slice());
        assert_eq!(member_totals(&traffic, "user-a", EP_HY2), (1380, 0));
        assert_eq!(member_totals(&traffic, "user-b", EP_HY2), (0, 1380));

        // Rebind removing peer-a & banning user-b: reconnect yields peer_revoked / AuthRejected.
        manager.prepare(hy2_snapshot(2, false, false)).unwrap();
        activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
            .await
            .unwrap();
        let client_a2 = Client::connect(cfg(), "user-a:pw-a").await.unwrap();
        let err = handshake_hy2(&client_a2, "user-a", VLAN_A, &ka)
            .await
            .err()
            .expect("revoked peer must fail");
        assert_eq!(err, ERROR_PEER_REVOKED);
        let banned = Client::connect(cfg(), "user-b:pw-b").await;
        assert!(matches!(
            banned,
            Err(xp_proxy_core::hysteria2::ClientError::AuthRejected)
        ));

        client_a.close().await;
        client_b.close().await;
        client_a2.close().await;
        assert!(runtime.stop_all().await);
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await
    .expect("Hysteria2 VLAN test timed out");
}

fn hy2_pin_tls(pin_hex: &str) -> rustls::ClientConfig {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let pin: [u8; 32] = hex::decode(pin_hex).unwrap().try_into().unwrap();
    #[derive(Debug)]
    struct Verifier([u8; 32]);
    impl rustls::client::danger::ServerCertVerifier for Verifier {
        fn verify_server_cert(
            &self,
            cert: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            if Sha256::digest(cert.as_ref()).as_slice() == self.0 {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::BadEncoding,
                ))
            }
        }
        fn verify_tls12_signature(
            &self,
            msg: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                msg,
                cert,
                dss,
                &rustls::crypto::ring::default_provider().signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            msg: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                msg,
                cert,
                dss,
                &rustls::crypto::ring::default_provider().signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier(pin)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    tls
}

fn tempfile_dir(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "xp-{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
