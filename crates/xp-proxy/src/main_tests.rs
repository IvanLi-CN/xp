use super::*;
use x25519_dalek::{PublicKey, StaticSecret};
use xp_proxy_core::reality::{RealityClientHelloConfig, build_client_hello};
use xp_transport::{DialOptions, Pool, RealitySpec, Target, TransportSpec};

#[tokio::test]
async fn outbound_returns_receive_window_for_repeated_and_large_responses() {
    use base64::Engine;
    use xp_proxy_core::control::{ListenerSnapshot, RealitySnapshot, UserSnapshot, XmuxSnapshot};
    timeout(Duration::from_secs(5), async {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let (mut tcp, _) = echo.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            for _ in 0..80 {
                let mut data = [0; 1024];
                tcp.read_exact(&mut data).await.unwrap();
                tcp.write_all(&data).await.unwrap();
            }
            tcp.write_all(&vec![77; 128 * 1024]).await.unwrap();
        });
        let remote = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = remote.local_addr().unwrap();
        let private = [9; 32];
        let public = PublicKey::from(&StaticSecret::from(private));
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let user = uuid::Uuid::new_v4();
        let snapshot = ListenerSnapshot::VlessXhttp {
            bind: address.to_string(),
            endpoint_id: String::new(),
            path: "/xp-xhttp".into(),
            xmux: XmuxSnapshot::default(),
            fallbacks: vec![],
            reality_tls_target: None,
            reality: RealitySnapshot {
                dest: "127.0.0.1:1".into(),
                server_names: vec!["example.test".into()],
                short_ids: vec!["aaaaaaaaaaaaaaaa".into()],
                private_key: encode(&private),
            },
        };
        let server = tokio::spawn(async move {
            let (tcp, _) = remote.accept().await.unwrap();
            handle_connection(
                tcp,
                vec![UserSnapshot {
                    uuid: user.to_string(),
                    user_id: String::new(),
                    ss2022_psk_b64: None,
                    hysteria2_password: None,
                }],
                snapshot,
                Arc::new(traffic::TrafficContext::fresh()),
                Arc::new(vlan_hub::VlanHubRegistry::new()),
            )
            .await
            .unwrap();
        });
        let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(local.local_addr().unwrap())
            .await
            .unwrap();
        client.set_nodelay(true).unwrap();
        let (tcp, _) = local.accept().await.unwrap();
        let pool = Arc::new(
            Pool::new(
                TransportSpec::Reality(Box::new(RealitySpec {
                    remote: address,
                    server_name: "example.test".into(),
                    server_public_key: encode(public.as_bytes()),
                    short_id: "aaaaaaaaaaaaaaaa".into(),
                    private_key: encode(&[7; 32]),
                    path: "/xp-xhttp".into(),
                    uuid: user,
                    xmux: xp_proxy_core::XmuxSettings::default(),
                })),
                DialOptions::default(),
            )
            .unwrap(),
        );
        let target = Target::new(origin.ip().to_string(), origin.port());
        let relay = tokio::spawn(async move { pool.relay(tcp, &target).await });
        for i in 0..80 {
            let data = [i as u8; 1024];
            client.write_all(&data).await.unwrap();
            let mut received = [0; 1024];
            client.read_exact(&mut received).await.unwrap();
            assert_eq!(received, data);
        }
        let mut bulk = vec![0; 128 * 1024];
        client.read_exact(&mut bulk).await.unwrap();
        assert_eq!(bulk, vec![77; 128 * 1024]);
        client.shutdown().await.unwrap();
        relay.await.unwrap().unwrap();
        echo_task.await.unwrap();
        server.abort();
    })
    .await
    .expect("outbound must release receive window beyond 65535 bytes");
}

#[test]
fn split_client_hello_preserves_buffered_tail() {
    let server_private = [9u8; 32];
    let config = RealityClientHelloConfig {
        server_name: "origin.example".into(),
        server_public_key: PublicKey::from(&StaticSecret::from(server_private)).to_bytes(),
        short_id: vec![1, 2, 3, 4, 5, 6, 7, 8],
        unix_seconds: 1_700_000_000,
        version: [1, 8, 0, 0],
        alpn: vec!["h2".into()],
    };
    let (hello, _) = build_client_hello(&config, [7u8; 32], [3u8; 32], [4u8; 16]).unwrap();
    let tail = b"buffered application bytes";
    let mut input = hello.clone();
    input.extend_from_slice(tail);
    let (parsed, buffered) = split_tls_client_hello(&input).unwrap();
    assert_eq!(parsed, hello);
    assert_eq!(buffered, tail);
}

#[test]
fn recognizes_http_methods_without_treating_vless_as_fallback() {
    assert!(is_http_request_byte(b'G'));
    assert!(is_http_request_byte(b'P'));
    assert!(is_http_request_byte(b'C'));
    assert!(!is_http_request_byte(1));
    assert!(!is_http_request_byte(b'Z'));
}

#[tokio::test]
async fn vless_listener_rejects_a_banned_membership_before_dialing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(address).await.unwrap();
    let (server, _) = listener.accept().await.unwrap();

    let user = uuid::Uuid::new_v4();
    let users = vec![xp_proxy_core::control::UserSnapshot {
        uuid: user.to_string(),
        user_id: "user-a".into(),
        ss2022_psk_b64: None,
        hysteria2_password: None,
    }];
    let traffic = Arc::new(traffic::TrafficContext::fresh());
    traffic.sync_memberships(&[("user-a".to_string(), "endpoint-a".to_string())]);

    let request = xp_proxy_core::vless::encode_tcp_request(user, ("127.0.0.1", 9), &[]).unwrap();
    client.write_all(&request).await.unwrap();

    let error = handle_vless(server, users, "endpoint-b".into(), traffic.clone())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("membership is not active"),
        "unexpected error: {error}"
    );
    let stats = traffic.membership_stats();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].uplink_total + stats[0].downlink_total, 0);
}
