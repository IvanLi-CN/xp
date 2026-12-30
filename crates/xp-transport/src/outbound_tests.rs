use super::*;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

#[test]
fn target_authority_brackets_ipv6_literals() {
    assert_eq!(
        Target::new("2001:db8::1", 443).authority(),
        "[2001:db8::1]:443"
    );
    assert_eq!(
        Target::new("[2001:db8::1]", 443).authority(),
        "[2001:db8::1]:443"
    );
    assert_eq!(
        Target::new("example.test", 443).authority(),
        "example.test:443"
    );
}

#[test]
fn target_address_keeps_domains_resolvable_upstream() {
    assert_eq!(
        Target::new("203.0.113.9", 80).ss_address(),
        SsAddress::Ip("203.0.113.9:80".parse().unwrap())
    );
    assert_eq!(
        Target::new("example.test", 80).ss_address(),
        SsAddress::Domain("example.test".into(), 80)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn released_slots_wake_all_waiters_before_their_first_notification_poll() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let pool = Arc::new(
        RealityPool::new(
            RealitySpec {
                remote: "127.0.0.1:1".parse().unwrap(),
                server_name: "example.test".into(),
                server_public_key: encode(&[9; 32]),
                private_key: encode(&[7; 32]),
                short_id: "aaaaaaaaaaaaaaaa".into(),
                path: "/xp-xhttp".into(),
                uuid: uuid::Uuid::new_v4(),
                xmux: XmuxSettings {
                    max_concurrency: 2,
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap(),
    );
    // Admission needs a live sender, but no request or remote protocol traffic.
    let (client, _peer) = tokio::io::duplex(4096);
    let (sender, connection) = h2::client::Builder::new().handshake(client).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let transport = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(2),
        requests: AtomicUsize::new(2),
        created: Instant::now(),
        dead: Arc::new(AtomicBool::new(false)),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    });
    pool.transports.lock().await.push(transport.clone());
    let occupied = [0, 1].map(|_| Lease {
        transport: transport.clone(),
        notify: pool.notify.clone(),
        reused: true,
    });
    // A blocking barrier inside an async hook can starve the runtime when both waiters land
    // on the same worker, so record arrival through a non-blocking channel instead.
    let (reached_tx, mut reached_rx) = tokio::sync::mpsc::unbounded_channel();
    *pool.wait_hook.lock().unwrap() = Some(Arc::new(move || {
        let _ = reached_tx.send(());
    }));
    let mut waiters = tokio::task::JoinSet::new();
    for _ in 0..2 {
        let pool = pool.clone();
        waiters.spawn(async move { pool.lease().await.unwrap() });
    }
    for _ in 0..2 {
        timeout(Duration::from_secs(1), reached_rx.recv())
            .await
            .expect("both waiters must reach the wait hook")
            .expect("wait hook sender must stay alive");
    }
    drop(occupied);
    let first = timeout(Duration::from_secs(1), waiters.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let second = timeout(Duration::from_secs(1), waiters.join_next())
        .await
        .expect("both free slots must be leased while the first replacement remains active")
        .unwrap()
        .unwrap();
    assert_eq!(transport.active.load(Ordering::SeqCst), 2);
    drop((first, second));
    assert_eq!(transport.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn draining_transport_with_active_lease_is_evicted_and_does_not_starve_new_leases() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    // Use an immediately refused loopback port so replacement dial fails fast instead of hanging.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let closed_addr = listener.local_addr().expect("addr");
    drop(listener);
    let pool = Arc::new(
        RealityPool::new(
            RealitySpec {
                remote: closed_addr,
                server_name: "example.test".into(),
                server_public_key: encode(&[9; 32]),
                private_key: encode(&[7; 32]),
                short_id: "aaaaaaaaaaaaaaaa".into(),
                path: "/xp-xhttp".into(),
                uuid: uuid::Uuid::new_v4(),
                xmux: XmuxSettings {
                    max_connections: 1,
                    max_concurrency: 16,
                    h_max_request_times: 1,
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap(),
    );
    let (client, _peer) = tokio::io::duplex(4096);
    let (sender, connection) = h2::client::Builder::new().handshake(client).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let draining = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(1),
        requests: AtomicUsize::new(1),
        created: Instant::now(),
        dead: Arc::new(AtomicBool::new(false)),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    });
    pool.transports.lock().await.push(Arc::clone(&draining));
    let held = Lease {
        transport: Arc::clone(&draining),
        notify: Arc::clone(&pool.notify),
        reused: true,
    };

    // Must evict the draining transport immediately and try dialing rather than blocking.
    let err = timeout(Duration::from_secs(2), pool.lease())
        .await
        .expect("lease must not deadlock on draining transport")
        .err()
        .expect("dial to closed port fails");
    assert!(
        !err.to_string().contains("saturated"),
        "expected dial attempt, got {err}"
    );
    assert!(
        pool.transports.lock().await.is_empty(),
        "draining transport must be evicted from active pool"
    );
    assert_eq!(draining.active.load(Ordering::SeqCst), 1);
    drop(held);
    assert_eq!(draining.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dead_transport_with_active_lease_is_evicted_immediately() {
    let pool = test_reality_pool(1);
    let (client, _peer) = tokio::io::duplex(4096);
    let (sender, connection) = h2::client::Builder::new().handshake(client).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let dead_transport = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(1),
        requests: AtomicUsize::new(1),
        created: Instant::now(),
        dead: Arc::new(AtomicBool::new(true)),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    });
    pool.transports
        .lock()
        .await
        .push(Arc::clone(&dead_transport));
    let held = Lease {
        transport: Arc::clone(&dead_transport),
        notify: Arc::clone(&pool.notify),
        reused: true,
    };

    let err = timeout(Duration::from_secs(2), pool.lease())
        .await
        .expect("lease must not wait on dead transport")
        .err()
        .expect("dial to closed port fails");
    assert!(
        !err.to_string().contains("saturated"),
        "expected dial attempt, got {err}"
    );
    assert!(pool.transports.lock().await.is_empty());
    drop(held);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_dial_does_not_hold_transports_lock_against_healthy_reuse() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    // Accept a TCP connection and never reply to TLS ClientHello so dial_transport hangs in-flight.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blackhole_addr = listener.local_addr().unwrap();
    let accepted = Arc::new(tokio::sync::Notify::new());
    let accepted_cb = Arc::clone(&accepted);
    let _accept_task = tokio::spawn(async move {
        if let Ok((_sock, _)) = listener.accept().await {
            accepted_cb.notify_one();
            std::future::pending::<()>().await;
        }
    });
    let pool = Arc::new(
        RealityPool::new(
            RealitySpec {
                remote: blackhole_addr,
                server_name: "example.test".into(),
                server_public_key: encode(&[9; 32]),
                private_key: encode(&[7; 32]),
                short_id: "aaaaaaaaaaaaaaaa".into(),
                path: "/xp-xhttp".into(),
                uuid: uuid::Uuid::new_v4(),
                xmux: XmuxSettings {
                    max_connections: 2,
                    max_concurrency: 1,
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap(),
    );
    let (client, _peer) = tokio::io::duplex(4096);
    let (sender, connection) = h2::client::Builder::new().handshake(client).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let healthy = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(1),
        requests: AtomicUsize::new(1),
        created: Instant::now(),
        dead: Arc::new(AtomicBool::new(false)),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    });
    pool.transports.lock().await.push(Arc::clone(&healthy));
    let held = Lease {
        transport: Arc::clone(&healthy),
        notify: Arc::clone(&pool.notify),
        reused: true,
    };

    // First waiter sees healthy at max_concurrency=1 and starts dialing slot #2.
    let dial_pool = Arc::clone(&pool);
    let dial_task = tokio::spawn(async move { dial_pool.lease().await });
    timeout(Duration::from_secs(2), accepted.notified())
        .await
        .expect("slot #2 dial must reach listener");

    // Releasing the existing healthy slot while slot #2 hangs must let another lease succeed.
    drop(held);
    let reused = timeout(Duration::from_millis(500), pool.lease())
        .await
        .expect("reuse must not wait on in-flight dial")
        .expect("reuse succeeds");
    assert!(reused.reused);
    drop(reused);
    dial_task.abort();
}

#[tokio::test]
async fn saturated_pool_times_out_instead_of_hanging_forever() {
    let (client, _peer) = tokio::io::duplex(4096);
    let (sender, connection) = h2::client::Builder::new().handshake(client).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    let busy = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(1),
        requests: AtomicUsize::new(1),
        created: Instant::now(),
        dead: Arc::new(AtomicBool::new(false)),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    });
    let pool = RealityPool::new(
        RealitySpec {
            remote: "127.0.0.1:1".parse().unwrap(),
            server_name: "example.test".into(),
            server_public_key: base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                [9; 32],
            ),
            private_key: base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                [7; 32],
            ),
            short_id: "aaaaaaaaaaaaaaaa".into(),
            path: "/xp-xhttp".into(),
            uuid: uuid::Uuid::new_v4(),
            xmux: XmuxSettings {
                max_connections: 1,
                max_concurrency: 1,
                ..Default::default()
            },
        },
        None,
    )
    .unwrap();
    *pool.lease_timeout_override.lock().unwrap() = Some(Duration::from_millis(80));
    pool.transports.lock().await.push(Arc::clone(&busy));

    let err = timeout(Duration::from_secs(1), pool.lease())
        .await
        .expect("lease must return within bounded timeout")
        .err()
        .expect("saturated lease must fail");
    assert!(
        err.to_string().contains("saturated"),
        "unexpected error: {err}"
    );
}

#[test]
fn hysteria2_rejects_tcp_stream_dialer() {
    #[derive(Debug)]
    struct DummyDialer;
    impl StreamDialer for DummyDialer {
        fn dial(&self, _target: Target) -> DialFuture<'_> {
            Box::pin(async { Err(TransportError::Connect("unused".into())) })
        }
    }
    let err = Pool::new(
        TransportSpec::Hysteria2(Hysteria2Spec {
            remote: "127.0.0.1:443".parse().unwrap(),
            server_name: "example.test".into(),
            auth: "user:pass".into(),
            cert_pin_sha256: None,
            obfs_password: None,
            allow_insecure: true,
        }),
        DialOptions {
            bind_iface: None,
            protector: None,
            dialer: Some(Arc::new(DummyDialer)),
            dial_target: None,
        },
    )
    .err()
    .expect("hysteria2 with dialer must fail");
    assert!(
        matches!(err, TransportError::Protocol(ref m) if m.contains("hysteria2")),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn ss2022_pool_chains_over_stream_dialer() {
    use xp_proxy_core::ss2022::{
        ReplayCache, ServerConfig as SsServerConfig, ServerUser as SsServerUser, accept_tcp,
    };
    const S_PSK: &str = "AQEBAQEBAQEBAQEBAQEBAQ==";
    const U_PSK: &str = "AgICAgICAgICAgICAgICAg==";

    // Echo target server.
    let echo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = [0u8; 64];
            if let Ok(n) = sock.read(&mut buf).await {
                let _ = sock.write_all(&buf[..n]).await;
            }
        }
    });

    // Landing SS2022 server.
    let landing_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let landing_addr = landing_listener.local_addr().unwrap();
    let ss_cfg = Arc::new(SsServerConfig {
        server_psk: [1u8; 16],
        users: vec![SsServerUser {
            user_id: "u1".into(),
            psk: [2u8; 16],
        }],
    });
    let replay = Arc::new(ReplayCache::new(64, Duration::from_secs(60)));
    tokio::spawn(async move {
        if let Ok((sock, _)) = landing_listener.accept().await
            && let Ok(mut session) = accept_tcp(sock, &ss_cfg, &replay).await
        {
            let target = match session.target().clone() {
                SsAddress::Ip(sa) => sa,
                SsAddress::Domain(h, p) => match tokio::net::lookup_host((h, p)).await {
                    Ok(mut it) => match it.next() {
                        Some(sa) => sa,
                        None => return,
                    },
                    Err(_) => return,
                },
            };
            if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                let _ = tokio::io::copy_bidirectional(&mut session, &mut outbound).await;
            }
        }
    });

    #[derive(Debug)]
    struct DirectTcpDialer(SocketAddr);
    impl StreamDialer for DirectTcpDialer {
        fn dial(&self, target: Target) -> DialFuture<'_> {
            let expected = self.0;
            Box::pin(async move {
                assert_eq!(target.port, expected.port());
                let tcp = TcpStream::connect(expected)
                    .await
                    .map_err(|e| TransportError::Connect(e.to_string()))?;
                Ok(Box::new(tcp) as Flow)
            })
        }
    }

    let pool = Pool::new(
        TransportSpec::Ss2022(Ss2022Spec {
            remote: "0.0.0.0:1".parse().unwrap(),
            server_psk: S_PSK.into(),
            user_psk: U_PSK.into(),
        }),
        DialOptions {
            bind_iface: None,
            protector: None,
            dialer: Some(Arc::new(DirectTcpDialer(landing_addr))),
            dial_target: Some(Target::new("landing.internal", landing_addr.port())),
        },
    )
    .expect("chained pool");

    let mut flow = pool
        .connect(&Target::new("127.0.0.1", echo_addr.port()))
        .await
        .expect("chained connect");
    flow.write_all(b"ping-chain").await.expect("write");
    let mut reply = [0u8; 10];
    flow.read_exact(&mut reply).await.expect("read");
    assert_eq!(&reply, b"ping-chain");
}

#[tokio::test]
async fn a_completed_flow_holds_and_then_releases_its_lease() {
    let reality = read_tests::pooling(vec![vec![0, 0, 7]]).await;
    let pool = Pool {
        kind: Kind::Reality(Box::new(reality)),
        protector: None,
    };
    let mut flow = timeout(
        Duration::from_secs(5),
        pool.connect(&Target::new("example.test", 80)),
    )
    .await
    .expect("connect must not stall")
    .expect("connect");
    let Kind::Reality(reality) = &pool.kind else {
        unreachable!("the pool wraps one reality pool");
    };
    assert_eq!(
        reality.transports.lock().await[0]
            .active
            .load(Ordering::SeqCst),
        1,
        "an open flow must hold its lease"
    );
    flow.write_all(b"hello").await.expect("upload");
    let mut reply = [0u8; 1];
    timeout(Duration::from_secs(5), flow.read_exact(&mut reply))
        .await
        .expect("the reply must arrive")
        .expect("payload");
    assert_eq!(reply, [7]);
    drop(flow);
    let transports = reality.transports.lock().await;
    assert_eq!(
        transports.len(),
        1,
        "a completed flow must not add a transport"
    );
    assert_eq!(
        transports[0].active.load(Ordering::SeqCst),
        0,
        "a dropped flow must release its lease"
    );
}

fn test_reality_pool(max_connections: u16) -> RealityPool {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    RealityPool::new(
        RealitySpec {
            remote: "127.0.0.1:1".parse().unwrap(),
            server_name: "example.test".into(),
            server_public_key: encode(&[9; 32]),
            private_key: encode(&[7; 32]),
            short_id: "aaaaaaaaaaaaaaaa".into(),
            path: "/xp-xhttp".into(),
            uuid: uuid::Uuid::new_v4(),
            xmux: XmuxSettings {
                max_connections,
                ..Default::default()
            },
        },
        None,
    )
    .expect("pool")
}

#[tokio::test]
async fn goaway_marks_transport_dead_and_prunes_from_pool() {
    let pool = test_reality_pool(1);
    let (client, server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut conn = h2::server::handshake(server).await.expect("server");
        if let Some(Ok((_req, _resp))) = conn.accept().await {
            conn.graceful_shutdown();
            let _ = conn.accept().await;
        }
        drop(conn);
    });
    let (sender, conn) = h2::client::Builder::new()
        .handshake(client)
        .await
        .expect("client");
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let dead = Arc::new(AtomicBool::new(false));
    let transport = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(0),
        requests: AtomicUsize::new(0),
        created: Instant::now(),
        dead: dead.clone(),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    });
    pool.transports.lock().await.push(transport.clone());

    let mut flow = pool
        .connect(&Target::new("example.test", 80))
        .await
        .expect("first stream");
    let mut buf = [0u8; 8];
    let _ = timeout(Duration::from_secs(2), flow.read(&mut buf)).await;
    drop(flow);
    let _ = server_task.await;
    // Allow driver/GOAWAY to propagate, then attempt a new stream on the closed transport.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = pool.connect(&Target::new("example.test", 80)).await;
    assert!(
        dead.load(Ordering::SeqCst),
        "GOAWAY/closed transport must be marked dead"
    );
    assert!(
        !pool.reusable(&transport),
        "dead transport must not be reused"
    );
}

#[tokio::test]
async fn thirty_five_completed_h2_probes_do_not_trigger_too_many_resets() {
    let pool = test_reality_pool(1);
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut conn = h2::server::handshake(server).await.expect("server");
        while let Some(Ok((req, mut resp))) = conn.accept().await {
            tokio::spawn(async move {
                let mut body = req.into_body();
                while let Some(Ok(chunk)) = body.data().await {
                    let _ = body.flow_control().release_capacity(chunk.len());
                }
                let http_resp = http::Response::builder()
                    .status(200)
                    .body(())
                    .expect("resp");
                let mut send = resp.send_response(http_resp, false).expect("send head");
                let payload = b"\x00\x00HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
                let _ = send.send_data(Bytes::from_static(payload), true);
            });
        }
    });
    let (sender, conn) = h2::client::Builder::new()
        .handshake(client)
        .await
        .expect("client");
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let dead = Arc::new(AtomicBool::new(false));
    pool.transports.lock().await.push(Arc::new(Transport {
        sender,
        active: AtomicUsize::new(0),
        requests: AtomicUsize::new(0),
        created: Instant::now(),
        dead: dead.clone(),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    }));

    let req = b"HEAD /generate_204 HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n";
    for idx in 0..35 {
        let mut flow = pool
            .connect(&Target::new("example.test", 80))
            .await
            .unwrap_or_else(|e| panic!("probe {idx} connect failed: {e}"));
        flow.write_all(req).await.expect("write HEAD");
        flow.shutdown().await.expect("shutdown");
        let mut out = Vec::new();
        timeout(Duration::from_secs(2), flow.read_to_end(&mut out))
            .await
            .expect("read probe")
            .expect("probe eof");
        assert!(out.starts_with(b"HTTP/"), "probe {idx} bad reply: {out:?}");
    }
    let _follow = pool
        .connect(&Target::new("example.test", 80))
        .await
        .expect("36th stream must succeed without too_many_resets");
    assert!(!dead.load(Ordering::SeqCst));
}

#[tokio::test]
async fn stalled_stream_drop_vindicates_healthy_h2_via_pong_without_killing() {
    let pool = test_reality_pool(1);
    let (client, server) = tokio::io::duplex(64 * 1024);
    let _server_task = tokio::spawn(async move {
        let mut conn = h2::server::handshake(server).await.expect("server");
        let mut held = Vec::new();
        while let Some(Ok(stream)) = conn.accept().await {
            // Hold the stream open without sending HTTP 200 (slow origin),
            // while continuing to drive the H2 connection so PING receives PONG.
            held.push(stream);
        }
    });
    let (sender, conn) = h2::client::Builder::new()
        .handshake(client)
        .await
        .expect("client");
    let dead = Arc::new(AtomicBool::new(false));
    let suspect = Arc::new(AtomicBool::new(false));
    let ping_now = Arc::new(tokio::sync::Notify::new());
    let driver = spawn_h2_driver(
        conn,
        dead.clone(),
        suspect.clone(),
        ping_now.clone(),
        pool.notify.clone(),
        Duration::ZERO,
        Duration::from_millis(250),
        Duration::from_millis(50),
    );
    pool.transports.lock().await.push(Arc::new(Transport {
        sender,
        active: AtomicUsize::new(0),
        requests: AtomicUsize::new(0),
        created: Instant::now(),
        dead: dead.clone(),
        suspect: suspect.clone(),
        ping_now,
        driver,
    }));

    let mut flow = pool
        .connect(&Target::new("slow-origin.test", 80))
        .await
        .expect("stream open");
    let mut buf = [0u8; 8];
    assert!(
        timeout(Duration::from_millis(40), flow.read(&mut buf))
            .await
            .is_err()
    );
    drop(flow);
    assert!(
        suspect.load(Ordering::SeqCst),
        "dropping a stream waiting for HTTP 200 must mark transport suspect"
    );

    let deadline = Instant::now() + Duration::from_millis(300);
    while suspect.load(Ordering::SeqCst) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !suspect.load(Ordering::SeqCst),
        "healthy H2 PONG must clear suspect flag"
    );
    assert!(!dead.load(Ordering::SeqCst), "healthy H2 must stay alive");
}

#[tokio::test]
async fn stalled_stream_drop_evicts_blackholed_h2_and_bypasses_suspect_on_lease() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let closed_addr = listener.local_addr().expect("addr");
    drop(listener);
    let pool = RealityPool::new(
        RealitySpec {
            remote: closed_addr,
            server_name: "example.test".into(),
            server_public_key: encode(&[9; 32]),
            private_key: encode(&[7; 32]),
            short_id: "aaaaaaaaaaaaaaaa".into(),
            path: "/xp-xhttp".into(),
            uuid: uuid::Uuid::new_v4(),
            xmux: XmuxSettings {
                max_connections: 2,
                max_concurrency: 16,
                ..Default::default()
            },
        },
        None,
    )
    .expect("pool");

    let (client, server) = tokio::io::duplex(64 * 1024);
    let _blackhole = tokio::spawn(async move {
        let _conn = h2::server::handshake(server).await.expect("server");
        // Stop polling the server connection to simulate a silent blackhole.
        std::future::pending::<()>().await;
    });
    let (sender, conn) = h2::client::Builder::new()
        .handshake(client)
        .await
        .expect("client");
    let dead = Arc::new(AtomicBool::new(false));
    let suspect = Arc::new(AtomicBool::new(false));
    let ping_now = Arc::new(tokio::sync::Notify::new());
    let driver = spawn_h2_driver(
        conn,
        dead.clone(),
        suspect.clone(),
        ping_now.clone(),
        pool.notify.clone(),
        Duration::ZERO,
        Duration::from_millis(150),
        Duration::from_millis(20),
    );
    let transport = Arc::new(Transport {
        sender,
        active: AtomicUsize::new(0),
        requests: AtomicUsize::new(0),
        created: Instant::now(),
        dead: dead.clone(),
        suspect: suspect.clone(),
        ping_now,
        driver,
    });
    pool.transports.lock().await.push(transport.clone());

    let mut flow = pool
        .connect(&Target::new("example.test", 80))
        .await
        .expect("stream open");
    let mut buf = [0u8; 8];
    assert!(
        timeout(Duration::from_millis(30), flow.read(&mut buf))
            .await
            .is_err()
    );
    drop(flow);
    assert!(suspect.load(Ordering::SeqCst));

    // Under max_connections=2, lease must bypass the suspect transport and try dialing fresh.
    let err = timeout(Duration::from_secs(2), pool.lease())
        .await
        .expect("lease returns")
        .err()
        .expect("dial to closed port fails");
    assert!(
        !err.to_string().contains("saturated"),
        "expected fresh dial attempt, got {err}"
    );

    tokio::time::sleep(Duration::from_millis(260)).await;
    assert!(
        dead.load(Ordering::SeqCst),
        "blackholed H2 must be marked dead after on-demand PING timeout"
    );
    assert!(!pool.reusable(&transport));
}

#[tokio::test]
async fn pool_reset_evicts_reality_transports_and_clears_hysteria2_cooldown() {
    let reality = test_reality_pool(2);
    let (client, _peer) = tokio::io::duplex(4096);
    let (sender, conn) = h2::client::Builder::new().handshake(client).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let dead = Arc::new(AtomicBool::new(false));
    reality.transports.lock().await.push(Arc::new(Transport {
        sender,
        active: AtomicUsize::new(0),
        requests: AtomicUsize::new(0),
        created: Instant::now(),
        dead: dead.clone(),
        suspect: Arc::new(AtomicBool::new(false)),
        ping_now: Arc::new(tokio::sync::Notify::new()),
        driver: driver.abort_handle(),
    }));
    let before_epoch = reality.epoch.load(Ordering::SeqCst);
    reality.reset().await;
    assert!(reality.transports.lock().await.is_empty());
    assert!(dead.load(Ordering::SeqCst));
    assert_eq!(reality.epoch.load(Ordering::SeqCst), before_epoch + 1);

    let hy2 = Pool::new(
        TransportSpec::Hysteria2(Hysteria2Spec {
            remote: "127.0.0.1:1".parse().unwrap(),
            server_name: "example.test".into(),
            auth: "user:pass".into(),
            cert_pin_sha256: None,
            obfs_password: None,
            allow_insecure: true,
        }),
        DialOptions::default(),
    )
    .expect("hy2 pool");
    if let Kind::Hysteria2 { peer, .. } = &hy2.kind {
        peer.lock().await.retry_at = Some(Instant::now() + Duration::from_secs(60));
    } else {
        panic!("expected hysteria2 kind");
    }
    hy2.reset().await;
    let err = hy2
        .connect(&Target::new("example.test", 80))
        .await
        .err()
        .expect("dial fails");
    assert!(
        !err.to_string().contains("cooling down"),
        "reset must clear hysteria2 reconnect cooldown, got: {err}"
    );
}

#[test]
fn keep_alive_duration_maps_disabled_negative_one_to_zero() {
    assert_eq!(reality_pool::keep_alive_duration(-1), Duration::ZERO);
    assert_eq!(reality_pool::keep_alive_duration(0), Duration::ZERO);
    assert_eq!(
        reality_pool::keep_alive_duration(20),
        Duration::from_secs(20)
    );
}

#[tokio::test]
async fn lease_clamps_dial_timeout_to_remaining_lease_deadline() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blackhole_addr = listener.local_addr().unwrap();
    let _accept = tokio::spawn(async move {
        if let Ok((_sock, _)) = listener.accept().await {
            std::future::pending::<()>().await;
        }
    });
    let pool = RealityPool::new(
        RealitySpec {
            remote: blackhole_addr,
            server_name: "example.test".into(),
            server_public_key: encode(&[9; 32]),
            private_key: encode(&[7; 32]),
            short_id: "aaaaaaaaaaaaaaaa".into(),
            path: "/xp-xhttp".into(),
            uuid: uuid::Uuid::new_v4(),
            xmux: XmuxSettings {
                max_connections: 1,
                ..Default::default()
            },
        },
        None,
    )
    .expect("pool");
    *pool.lease_timeout_override.lock().unwrap() = Some(Duration::from_millis(120));
    let started = Instant::now();
    let err = pool
        .lease()
        .await
        .err()
        .expect("clamped dial must time out");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "dial ignored lease deadline and ran {:?}",
        started.elapsed()
    );
    assert!(err.to_string().contains("timed out"), "{err}");
}

#[test]
fn hysteria2_sync_reset_ignores_stale_lower_epoch() {
    let mut peer = Hysteria2Peer::default();
    peer.sync_reset(2);
    assert_eq!(peer.applied_reset_epoch, 2);
    let cooldown = Instant::now() + Duration::from_secs(30);
    peer.retry_at = Some(cooldown);
    peer.sync_reset(1);
    assert_eq!(peer.applied_reset_epoch, 2);
    assert_eq!(peer.retry_at, Some(cooldown));
}
