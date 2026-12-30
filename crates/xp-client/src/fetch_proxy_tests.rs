use super::*;
use crate::config::{ServerConfig, TransportConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xp_proxy_core::ss2022::{
    ReplayCache, ServerConfig as SsServerConfig, ServerUser, SsAddress, accept_tcp, decode_psk_b64,
};

const SERVER_PSK_B64: &str = "AQEBAQEBAQEBAQEBAQEBAQ==";
const USER_PSK_B64: &str = "AgICAgICAgICAgICAgICAg==";

async fn spawn_origin(response: Vec<u8>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req).await;
            let _ = stream.write_all(&response).await;
            let _ = stream.shutdown().await;
        }
    });
    addr
}

async fn spawn_ss_proxy(origin: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ss");
    let addr = listener.local_addr().expect("ss addr");
    let cfg = Arc::new(SsServerConfig {
        server_psk: decode_psk_b64(SERVER_PSK_B64).expect("server psk"),
        users: vec![ServerUser {
            user_id: "u-fetch-test".to_owned(),
            psk: decode_psk_b64(USER_PSK_B64).expect("user psk"),
        }],
    });
    let replay = Arc::new(ReplayCache::new(32, Duration::from_secs(60)));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cfg = Arc::clone(&cfg);
            let replay = Arc::clone(&replay);
            tokio::spawn(async move {
                let Ok(mut session) = accept_tcp(stream, &cfg, &replay).await else {
                    return;
                };
                if matches!(
                    session.target(),
                    SsAddress::Domain(host, _) if host == "rules.example.invalid"
                ) && let Ok(mut upstream) = TcpStream::connect(origin).await
                {
                    let _ = tokio::io::copy_bidirectional(&mut session, &mut upstream).await;
                }
            });
        }
    });
    addr
}

fn ss_endpoint(addr: SocketAddr) -> Endpoint {
    Endpoint {
        id: "ep-ss".to_owned(),
        name: "local-ss".to_owned(),
        node_id: Some("n1".to_owned()),
        node_name: Some("local".to_owned()),
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: addr.to_string(),
            transport: TransportConfig::Ss2022 {
                server_psk: SERVER_PSK_B64.to_owned(),
                user_psk: USER_PSK_B64.to_owned(),
            },
        },
    }
}

#[tokio::test]
async fn external_fetcher_falls_back_to_ss2022_proxy_when_direct_fails() {
    let origin = spawn_origin(
        b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\nDOMAIN,a.test,Mock"
            .to_vec(),
    )
    .await;
    let ss_addr = spawn_ss_proxy(origin).await;
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![ss_endpoint(ss_addr)],
    );
    let body = fetcher
        .fetch_text_bounded("http://rules.example.invalid/list.txt", 1024)
        .await
        .expect("proxy fallback must succeed");
    assert_eq!(body, "DOMAIN,a.test,Mock");
    assert!(fetcher.direct_failed.load(Ordering::Acquire));
}

#[tokio::test]
async fn fetch_bytes_via_pool_rejects_internal_ip_redirect() {
    let origin = spawn_origin(
        concat!(
            "HTTP/1.1 302 Found\r\n",
            "Location: http://127.0.0.1:9/secret\r\n",
            "Content-Length: 0\r\n\r\n"
        )
        .as_bytes()
        .to_vec(),
    )
    .await;
    let ss_addr = spawn_ss_proxy(origin).await;
    let ep = ss_endpoint(ss_addr);
    let pool = build_pool_with_protector(&ep.server, ss_addr, None).expect("build pool");
    let err = fetch_bytes_via_pool(
        &pool,
        "http://rules.example.invalid/redirect",
        &[],
        1024,
        Duration::from_secs(5),
    )
    .await
    .expect_err("redirect to internal address must fail");
    assert!(format!("{err:#}").contains("internal address"), "{err:#}");
}

fn dead_ss_endpoint() -> Endpoint {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind dead port");
    let addr = listener.local_addr().expect("dead addr");
    drop(listener);
    let mut endpoint = ss_endpoint(addr);
    endpoint.id = "ep-dead".to_owned();
    endpoint.name = "dead-ss".to_owned();
    endpoint
}

#[tokio::test]
async fn external_fetcher_skips_a_dead_proxy_endpoint_and_caches_the_live_one() {
    let origin = spawn_origin(
        b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\nDOMAIN,a.test,Mock"
            .to_vec(),
    )
    .await;
    let live = ss_endpoint(spawn_ss_proxy(origin).await);
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![dead_ss_endpoint(), live],
    );
    let body = fetcher
        .fetch_text_bounded("http://rules.example.invalid/list.txt", 1024)
        .await
        .expect("the live endpoint must serve the fetch");
    assert_eq!(body, "DOMAIN,a.test,Mock");
    let cached = fetcher
        .proxy_state
        .lock()
        .await
        .cached
        .as_ref()
        .map(|(i, _)| *i);
    assert_eq!(cached, Some(1), "the working endpoint is remembered");
}

#[tokio::test]
async fn external_fetcher_reports_failure_when_every_proxy_endpoint_is_dead() {
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![dead_ss_endpoint()],
    );
    let error = fetcher
        .fetch_text_bounded("http://rules.example.invalid/list.txt", 1024)
        .await
        .expect_err("no endpoint can serve it");
    assert!(!format!("{error:#}").is_empty());
    assert!(fetcher.proxy_state.lock().await.cached.is_none());
}

#[tokio::test]
async fn external_fetcher_without_endpoints_names_the_missing_fallback() {
    let fetcher = ExternalFetcher::new(Vec::new(), FetchOptions::default(), Vec::new());
    let error = fetcher
        .fetch_text_bounded("http://rules.example.invalid/list.txt", 1024)
        .await
        .expect_err("direct fails and there is no proxy");
    assert!(
        format!("{error:#}").contains("no proxy endpoints"),
        "{error:#}"
    );
}

#[tokio::test]
async fn external_fetcher_geoip_falls_back_to_the_proxy_with_binary_bodies() {
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n".to_vec();
    response.extend_from_slice(&[0, 1, 2, 0xfe, 0xff, 7]);
    let origin = spawn_origin(response).await;
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![ss_endpoint(spawn_ss_proxy(origin).await)],
    );
    let bytes = fetcher
        .fetch_geoip_bytes("http://rules.example.invalid/geoip.metadb")
        .await
        .expect("geoip proxy fallback");
    assert_eq!(bytes, vec![0, 1, 2, 0xfe, 0xff, 7]);
}

#[tokio::test]
async fn origin_http_404_keeps_cached_proxy_pool_and_overall_timeout_stops_retries() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let origin = listener.local_addr().expect("origin addr");
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits_srv = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/missing") {
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                        .await;
                } else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    let good_proxy = spawn_ss_proxy(origin).await;
    let dead_proxy = {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("unused port");
        l.local_addr().expect("dead addr")
    };
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![ss_endpoint(good_proxy), ss_endpoint(dead_proxy)],
    );
    let ok = fetcher
        .fetch_text_bounded("http://rules.example.invalid/ok", 1024)
        .await
        .expect("prime cached pool");
    assert_eq!(ok, "ok");

    let err = fetcher
        .fetch_text_bounded("http://rules.example.invalid/missing", 1024)
        .await
        .expect_err("404 must fail");
    assert!(format!("{err:#}").contains("HTTP 404"), "{err:#}");
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "HTTP 404 must not replay across other proxy endpoints"
    );
    assert!(
        fetcher.proxy_state.lock().await.cached.is_some(),
        "HTTP 404 from origin must not evict a healthy cached proxy pool"
    );

    let expired = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![ss_endpoint(dead_proxy)],
    )
    .with_overall_timeout(Duration::from_millis(0));
    assert!(expired.is_expired());
    let timeout_err = expired
        .fetch_text_bounded("http://rules.example.invalid/ok", 1024)
        .await
        .expect_err("expired fetcher must fail immediately");
    assert!(
        format!("{timeout_err:#}").contains("overall timeout"),
        "{timeout_err:#}"
    );
}

#[tokio::test]
async fn origin_tcp_reset_does_not_blacklist_healthy_proxy_for_later_fetches() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let origin = listener.local_addr().expect("origin addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("/reset") {
                    drop(socket);
                    return;
                }
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let proxy = spawn_ss_proxy(origin).await;
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![ss_endpoint(proxy)],
    );
    assert_eq!(
        fetcher
            .fetch_text_bounded("http://rules.example.invalid/ok1", 1024)
            .await
            .expect("ok1"),
        "ok"
    );
    assert!(
        fetcher
            .fetch_text_bounded("http://rules.example.invalid/reset", 1024)
            .await
            .is_err(),
        "reset must fail"
    );
    assert!(
        fetcher.proxy_state.lock().await.cached.is_some(),
        "origin reset must keep cached proxy"
    );
    assert!(
        !fetcher.proxy_state.lock().await.failed_indices.contains(&0),
        "origin reset must not blacklist healthy proxy"
    );
    assert_eq!(
        fetcher
            .fetch_text_bounded("http://rules.example.invalid/ok2", 1024)
            .await
            .expect("ok2 must reuse the same proxy"),
        "ok"
    );
}

#[tokio::test]
async fn concurrent_fetches_reuse_cached_proxy_discovered_by_sibling() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let origin = listener.local_addr().expect("origin addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    let live = ss_endpoint(spawn_ss_proxy(origin).await);
    let fetcher = Arc::new(ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![dead_ss_endpoint(), live],
    ));
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..4 {
        let fetcher = Arc::clone(&fetcher);
        tasks.spawn(async move {
            fetcher
                .fetch_text_bounded(&format!("http://rules.example.invalid/p{i}"), 1024)
                .await
        });
    }
    while let Some(res) = tasks.join_next().await {
        assert_eq!(res.expect("task").expect("fetch"), "ok");
    }
    let state = fetcher.proxy_state.lock().await;
    assert_eq!(state.cached.as_ref().map(|(i, _)| *i), Some(1));
    assert!(state.failed_indices.contains(&0));
    assert!(!state.failed_indices.contains(&1));
}

#[tokio::test]
async fn unproven_broken_ss2022_psk_proxy_and_terminal_error_are_not_cached() {
    let origin = spawn_origin(
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
    )
    .await;
    let bad_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind bad ss");
    let bad_addr = bad_listener.local_addr().expect("bad ss addr");
    let bad_cfg = Arc::new(SsServerConfig {
        server_psk: decode_psk_b64(SERVER_PSK_B64).expect("server psk"),
        users: vec![ServerUser {
            user_id: "u-mismatch".to_owned(),
            psk: decode_psk_b64(SERVER_PSK_B64).expect("different psk"),
        }],
    });
    let replay = Arc::new(ReplayCache::new(32, Duration::from_secs(60)));
    tokio::spawn(async move {
        while let Ok((stream, _)) = bad_listener.accept().await {
            let cfg = Arc::clone(&bad_cfg);
            let replay = Arc::clone(&replay);
            tokio::spawn(async move {
                let _ = accept_tcp(stream, &cfg, &replay).await;
            });
        }
    });
    let live_addr = spawn_ss_proxy(origin).await;
    let mut bad_ep = ss_endpoint(bad_addr);
    bad_ep.id = "ep-bad-psk".to_owned();
    let fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![bad_ep, ss_endpoint(live_addr)],
    );
    let body = fetcher
        .fetch_text_bounded("http://rules.example.invalid/ok", 1024)
        .await
        .expect("live proxy must succeed after 0-RTT PSK mismatch");
    assert_eq!(body, "ok");
    let state = fetcher.proxy_state.lock().await;
    assert_eq!(state.cached.as_ref().map(|(i, _)| *i), Some(1));
    assert!(!state.failed_indices.contains(&0));
    drop(state);

    let terminal_fetcher = ExternalFetcher::new(
        Vec::new(),
        FetchOptions::default(),
        vec![ss_endpoint(live_addr)],
    );
    let err = terminal_fetcher
        .fetch_via_fallback_pools("http://127.0.0.1:9/secret", 1024, Duration::from_secs(2))
        .await
        .expect_err("internal address must fail as terminal");
    assert!(format!("{err:#}").contains("internal address"), "{err:#}");
    assert!(terminal_fetcher.proxy_state.lock().await.cached.is_none());
}
