use super::*;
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
