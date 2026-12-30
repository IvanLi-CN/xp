//! Fixed-target and pooled outbound tests.

use super::*;
use base64::Engine;
use x25519_dalek::{PublicKey, StaticSecret};
use xp_proxy_core::control::UserSnapshot;
use xp_transport::{DialOptions, Pool, RealitySpec, Target, TransportSpec, reality_tls};

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn reality_pool(
    remote: std::net::SocketAddr,
    public: [u8; 32],
    uuid: uuid::Uuid,
    xmux: xp_proxy_core::XmuxSettings,
) -> Arc<Pool> {
    Arc::new(
        Pool::new(
            TransportSpec::Reality(Box::new(RealitySpec {
                remote,
                server_name: "example.test".into(),
                server_public_key: encode(&public),
                private_key: encode(&[7; 32]),
                short_id: "aaaaaaaaaaaaaaaa".into(),
                path: "/xp-xhttp".into(),
                uuid,
                xmux,
            })),
            DialOptions::default(),
        )
        .unwrap(),
    )
}

fn vless_snapshot(bind: std::net::SocketAddr, private: [u8; 32]) -> ListenerSnapshot {
    ListenerSnapshot::VlessXhttp {
        bind: bind.to_string(),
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
    }
}

/// Serves one REALITY/XHTTP listener and counts accepted transports.
fn serve_vless(
    listener: TcpListener,
    user: uuid::Uuid,
    private: [u8; 32],
) -> (
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let snapshot = vless_snapshot(listener.local_addr().unwrap(), private);
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = accepted.clone();
    let task = tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let snapshot = snapshot.clone();
            tokio::spawn(async move {
                crate::handle_connection(
                    tcp,
                    vec![UserSnapshot {
                        uuid: user.to_string(),
                        user_id: String::new(),
                        ss2022_psk_b64: None,
                        hysteria2_password: None,
                    }],
                    snapshot,
                    Arc::new(crate::traffic::TrafficContext::fresh()),
                    Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
                )
                .await
                .unwrap();
            });
        }
    });
    (accepted, task)
}

async fn session(
    hold_response: bool,
) -> (
    TcpStream,
    tokio::task::JoinHandle<Result<()>>,
    tokio::task::JoinHandle<()>,
) {
    let remote = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = remote.local_addr().unwrap();
    let private = [9; 32];
    let public = PublicKey::from(&StaticSecret::from(private));
    let server = tokio::spawn(async move {
        let (mut tcp, _) = remote.accept().await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let mut header = [0; 5];
        tcp.read_exact(&mut header).await.unwrap();
        let size = u16::from_be_bytes([header[3], header[4]]) as usize;
        let mut hello = header.to_vec();
        hello.resize(5 + size, 0);
        tcp.read_exact(&mut hello[5..]).await.unwrap();
        let parsed = parse_client_hello(&hello).unwrap();
        let authenticated = authenticate_client_hello_with_policy(
            &parsed,
            private,
            &[[0xaa; 8]],
            &["example.test".into()],
            None,
            0,
        )
        .unwrap();
        let tls = reality_tls::accept(hello, Vec::new(), tcp, &authenticated, "example.test")
            .await
            .unwrap();
        let mut connection = h2::server::handshake(tls).await.unwrap();
        let (mut request, mut response) = connection.accept().await.unwrap().unwrap();
        let mut drivers = tokio::task::JoinSet::new();
        drivers.spawn(async move { while connection.accept().await.is_some() {} });
        let data = request.body_mut().data().await.unwrap().unwrap();
        assert!(
            decode_request(&data).is_ok(),
            "actual VLESS request required"
        );
        request
            .body_mut()
            .flow_control()
            .release_capacity(data.len())
            .unwrap();
        let mut send = response
            .send_response(http::Response::new(()), false)
            .unwrap();
        send.send_data(bytes::Bytes::from_static(&[0, 0, 42]), false)
            .unwrap();
        if hold_response {
            // A remote target may remain silent indefinitely after client reset.
            std::future::pending::<()>().await;
        } else {
            while let Some(data) = request.body_mut().data().await {
                let data = data.unwrap();
                request
                    .body_mut()
                    .flow_control()
                    .release_capacity(data.len())
                    .unwrap();
            }
            send.send_data(bytes::Bytes::from_static(&[77]), true)
                .unwrap();
            // Keep the driver alive until the downstream has read its response.
            std::future::pending::<()>().await;
        }
    });
    let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(local.local_addr().unwrap())
        .await
        .unwrap();
    let (tcp, _) = local.accept().await.unwrap();
    let uuid = uuid::Uuid::new_v4();
    let pool = reality_pool(address, *public.as_bytes(), uuid, Default::default());
    let target = Target::new("127.0.0.1", 80);
    (
        client,
        tokio::spawn(async move { pool.relay(tcp, &target).await.map_err(anyhow::Error::from) }),
        server,
    )
}

#[tokio::test]
async fn reset_cancels_silent_outbound_response() {
    timeout(Duration::from_secs(5), async {
        let (mut client, mut relay, server) = session(true).await;
        assert_eq!(client.read_u8().await.unwrap(), 42);
        socket2::SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(client);
        let result = timeout(Duration::from_millis(150), &mut relay).await;
        server.abort();
        relay.abort();
        assert!(
            result.is_ok(),
            "local reset must cancel a silent remote response"
        );
        assert!(result.unwrap().unwrap().is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn graceful_upload_eof_preserves_downstream_response() {
    timeout(Duration::from_secs(5), async {
        let (mut client, relay, server) = session(false).await;
        assert_eq!(client.read_u8().await.unwrap(), 42);
        client.shutdown().await.unwrap();
        assert_eq!(client.read_u8().await.unwrap(), 77);
        let mut tail = [0; 1];
        assert_eq!(client.read(&mut tail).await.unwrap(), 0);
        relay.await.unwrap().unwrap();
        server.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn pooled_reality_h2_preserves_large_payloads_and_releases_streams() {
    pooled_transfer(8, 1024 * 1024, Default::default(), 1).await;
}

#[tokio::test]
async fn default_pool_accepts_64_concurrent_clients() {
    pooled_transfer(64, 1024, Default::default(), 1).await;
}

#[tokio::test]
async fn pool_retires_exhausted_transports_without_rejecting_clients() {
    pooled_transfer(
        3,
        1024,
        xp_proxy_core::XmuxSettings {
            h_max_request_times: 1,
            ..Default::default()
        },
        3,
    )
    .await;
}

#[tokio::test]
async fn connection_reuse_one_allows_exactly_one_request_per_transport() {
    pooled_transfer(
        3,
        1024,
        xp_proxy_core::XmuxSettings {
            c_max_reuse_times: 1,
            ..Default::default()
        },
        3,
    )
    .await;
}

#[tokio::test]
async fn one_pool_routes_each_flow_to_its_own_target() {
    timeout(Duration::from_secs(15), async {
        async fn origin(
            payload: &'static [u8],
        ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let (mut tcp, _) = listener.accept().await.unwrap();
                    tokio::spawn(async move {
                        let _ = tcp.write_all(payload).await;
                        let _ = tcp.shutdown().await;
                    });
                }
            });
            (address, task)
        }
        let (origin_a, origin_a_task) = origin(b"alpha").await;
        let (origin_b, origin_b_task) = origin(b"bravo").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = listener.local_addr().unwrap();
        let private = [9u8; 32];
        let public = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(private));
        let user = uuid::Uuid::new_v4();
        let (accepted, server) = serve_vless(listener, user, private);
        let pool = reality_pool(remote, *public.as_bytes(), user, Default::default());
        let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local.local_addr().unwrap();
        let mut clients = Vec::new();
        for _ in 0..2 {
            clients.push(TcpStream::connect(local_addr).await.unwrap());
        }
        let mut relays = Vec::new();
        for target in [origin_a, origin_b] {
            let (tcp, _) = local.accept().await.unwrap();
            let pool = pool.clone();
            relays.push(tokio::spawn(async move {
                pool.relay(tcp, &Target::new(target.ip().to_string(), target.port()))
                    .await
                    .unwrap();
            }));
        }
        for (mut client, want) in clients
            .into_iter()
            .zip([b"alpha".as_slice(), b"bravo".as_slice()])
        {
            let mut data = Vec::new();
            client.read_to_end(&mut data).await.unwrap();
            assert_eq!(data, want, "each flow must reach its own target");
            client.shutdown().await.unwrap();
        }
        for relay in relays {
            relay.await.unwrap();
        }
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one pool must reuse one transport across targets"
        );
        server.abort();
        origin_a_task.abort();
        origin_b_task.abort();
    })
    .await
    .expect("per-flow targets must not share a destination");
}

async fn pooled_transfer(
    concurrency: usize,
    payload_size: usize,
    xmux: xp_proxy_core::XmuxSettings,
    expected_transports: usize,
) {
    timeout(Duration::from_secs(15), async {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            loop {
                let (tcp, _) = echo.accept().await.unwrap();
                tokio::spawn(async move {
                    let (mut read, mut write) = tcp.into_split();
                    tokio::io::copy(&mut read, &mut write).await.unwrap();
                });
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = listener.local_addr().unwrap();
        let private = [9u8; 32];
        let public = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(private));
        let user = uuid::Uuid::new_v4();
        let (accepted, server) = serve_vless(listener, user, private);
        let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local.local_addr().unwrap();
        let pool = reality_pool(remote, *public.as_bytes(), user, xmux);
        let target = Target::new(origin.ip().to_string(), origin.port());
        let shared = pool.clone();
        let relay = tokio::spawn(async move {
            let mut tasks = Vec::new();
            for _ in 0..concurrency {
                let (tcp, _) = local.accept().await.unwrap();
                tcp.set_nodelay(true).unwrap();
                let pool = shared.clone();
                let target = target.clone();
                tasks.push(tokio::spawn(async move {
                    pool.relay(tcp, &target).await.unwrap();
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }
        });
        let mut clients = Vec::new();
        for _ in 0..concurrency {
            clients.push(tokio::spawn(async move {
                let tcp = TcpStream::connect(local_addr).await.unwrap();
                let (mut read, mut write) = tcp.into_split();
                let upload = async {
                    write.write_all(&vec![42u8; payload_size]).await.unwrap();
                    write.shutdown().await.unwrap();
                };
                let download = async {
                    let mut bytes = Vec::new();
                    read.read_to_end(&mut bytes).await.unwrap();
                    assert_eq!(bytes, vec![42u8; payload_size]);
                };
                tokio::join!(upload, download);
            }));
        }
        for client in clients {
            client.await.unwrap();
        }
        relay.await.unwrap();
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            expected_transports,
            "pool must respect transport reuse limits"
        );
        server.abort();
        echo_task.abort();
    })
    .await
    .expect("large bidirectional H2 traffic must not stall on flow control");
}
