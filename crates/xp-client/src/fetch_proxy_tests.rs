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
