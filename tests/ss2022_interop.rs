//! L2 interop: reference implementations on both sides (REQ-SS2022-060/061/062).
//!
//! These tests assume the peers started by `scripts/e2e/run-ss2022-interop.sh`:
//!
//! * Xray `26.3.27` SOCKS client  -> `xp-proxy` SS2022 listener (primary direction)
//! * Mihomo `v1.19.29` mixed port -> `xp-proxy` SS2022 listener (subscription truth)
//! * the reference `shadowsocks` client -> Xray SS2022 inbound (reference as server)
//!
//! Every test binds the same `XP_E2E_SS_PORT`, so the script runs them with
//! `--test-threads=1`; a process lock here keeps that true even when invoked by hand.
//!
//! ```sh
//! scripts/e2e/run-ss2022-interop.sh
//! ```

#[path = "support/ss2022_harness.rs"]
mod harness;

use std::{net::SocketAddr, process::Command, time::Duration};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    time::timeout,
};

use harness::{
    ENDPOINT_ID, ProxyFixture, REPLY_WAIT, assert_reference_tcp_rejected, password, psk_b64,
    reference_tcp_roundtrip, reference_udp_roundtrip, snapshot_v3, spawn_tcp_echo, spawn_udp_echo,
};

const HTTP_BODY: &str = "xp-ss2022-interop-ok";
const MIHOMO_VERSION: &str = "v1.19.29";

/// Serializes the tests: they share one listener port and one set of peer configs.
static PEER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn env_string(key: &str) -> String {
    std::env::var(key)
        .unwrap_or_else(|_| panic!("missing {key}; run `scripts/e2e/run-ss2022-interop.sh`"))
}

fn env_u16(key: &str) -> u16 {
    env_string(key)
        .parse()
        .unwrap_or_else(|_| panic!("{key} is not a port"))
}

/// Starts a real `xp-proxy` listener for the port the peer configs target.
async fn start_proxy() -> ProxyFixture {
    let port = env_u16("XP_E2E_SS_PORT");
    let server_psk = env_string("XP_E2E_SS_SERVER_PSK");
    let user1_psk = env_string("XP_E2E_SS_USER1_PSK");
    let user2_psk = env_string("XP_E2E_SS_USER2_PSK");
    let users = vec![
        ("ss2022-interop-user-1".to_string(), Some(user1_psk.clone())),
        ("ss2022-interop-user-2".to_string(), Some(user2_psk)),
    ];
    let memberships = vec![
        ("ss2022-interop-user-1".to_string(), ENDPOINT_ID.to_string()),
        ("ss2022-interop-user-2".to_string(), ENDPOINT_ID.to_string()),
    ];
    let snapshot = snapshot_v3(port, &server_psk, &users, &memberships);
    ProxyFixture::start(snapshot).await
}

/// Minimal HTTP/1.1 echo target reachable through a SOCKS proxy.
fn spawn_http_echo() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind HTTP echo");
    listener
        .set_nonblocking(true)
        .expect("nonblocking HTTP echo");
    let address = listener.local_addr().expect("HTTP echo address");
    let listener = TcpListener::from_std(listener).expect("adopt HTTP echo listener");
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    HTTP_BODY.len(),
                    HTTP_BODY
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, task)
}

fn socks_client(socks_port: u16) -> reqwest::Client {
    reqwest::Client::builder()
        .proxy(
            reqwest::Proxy::all(format!("socks5h://127.0.0.1:{socks_port}"))
                .expect("build the SOCKS proxy"),
        )
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build the interop HTTP client")
}

async fn fetch_through(client: &reqwest::Client, target: SocketAddr) -> Result<String, String> {
    let response = client
        .get(format!("http://{target}/"))
        .send()
        .await
        .map_err(|error| format!("request through the reference client: {error}"))?;
    response
        .text()
        .await
        .map_err(|error| format!("read response body: {error}"))
}

fn assert_mihomo_version(binary: &str) {
    let output = Command::new(binary)
        .arg("-v")
        .output()
        .expect("run the Mihomo version check");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && text.contains(MIHOMO_VERSION),
        "interop evidence is bound to Mihomo {MIHOMO_VERSION}, got: {text}"
    );
}

#[tokio::test]
#[ignore = "requires the interop peers; run via scripts/e2e/run-ss2022-interop.sh"]
async fn xray_client_reaches_the_native_listener() {
    let _lock = PEER_LOCK.lock().await;
    let _proxy = start_proxy().await;
    let (target, echo) = spawn_http_echo();
    let client = socks_client(env_u16("XP_E2E_XRAY_CLIENT_SOCKS"));
    let body = timeout(REPLY_WAIT * 2, fetch_through(&client, target))
        .await
        .expect("Xray client request timed out")
        .expect("Xray client request");
    assert_eq!(body, HTTP_BODY);
    echo.abort();
}

#[tokio::test]
#[ignore = "requires the interop peers; run via scripts/e2e/run-ss2022-interop.sh"]
async fn mihomo_subscription_entry_reaches_the_native_listener() {
    let _lock = PEER_LOCK.lock().await;
    let _proxy = start_proxy().await;
    assert_mihomo_version(&env_string("XP_E2E_MIHOMO_BIN"));
    let (target, echo) = spawn_http_echo();
    let client = socks_client(env_u16("XP_E2E_MIHOMO_MIXED_PORT"));
    let body = timeout(REPLY_WAIT * 2, fetch_through(&client, target))
        .await
        .expect("Mihomo request timed out")
        .expect("Mihomo request");
    assert_eq!(body, HTTP_BODY);
    echo.abort();
}

#[tokio::test]
#[ignore = "requires the interop peers; run via scripts/e2e/run-ss2022-interop.sh"]
async fn xray_client_with_wrong_credentials_cannot_escape() {
    let _lock = PEER_LOCK.lock().await;
    let _proxy = start_proxy().await;
    let (target, echo) = spawn_http_echo();
    let client = socks_client(env_u16("XP_E2E_XRAY_CLIENT_BAD_SOCKS"));
    let result = timeout(REPLY_WAIT * 2, fetch_through(&client, target)).await;
    match result {
        Ok(Ok(body)) => panic!("a wrong user PSK must not reach the target, got: {body}"),
        Ok(Err(_)) | Err(_) => {}
    }
    echo.abort();
}

#[tokio::test]
#[ignore = "requires the interop peers; run via scripts/e2e/run-ss2022-interop.sh"]
async fn our_client_reaches_the_reference_xray_server_tcp_and_udp() {
    let _lock = PEER_LOCK.lock().await;
    let server = SocketAddr::from(([127, 0, 0, 1], env_u16("XP_E2E_XRAY_SS_SERVER_PORT")));
    let user_psk = env_string("XP_E2E_SS_USER1_PSK");
    let candidate = password(&env_string("XP_E2E_SS_SERVER_PSK"), &user_psk);

    let (tcp_target, tcp_echo) = spawn_tcp_echo();
    let payload = vec![0x7Eu8; 256 * 1024];
    timeout(
        REPLY_WAIT * 2,
        reference_tcp_roundtrip(server, &candidate, tcp_target, &payload),
    )
    .await
    .expect("Xray SS TCP roundtrip timed out")
    .expect("Xray SS TCP roundtrip");
    tcp_echo.abort();

    let (udp_target, udp_echo) = spawn_udp_echo().await;
    timeout(
        REPLY_WAIT,
        reference_udp_roundtrip(server, &candidate, udp_target, b"xray ss2022 udp echo"),
    )
    .await
    .expect("Xray SS UDP roundtrip timed out")
    .expect("Xray SS UDP roundtrip");
    udp_echo.abort();
}

#[tokio::test]
#[ignore = "requires the interop peers; run via scripts/e2e/run-ss2022-interop.sh"]
async fn reference_xray_server_rejects_an_unknown_user() {
    let _lock = PEER_LOCK.lock().await;
    let server = SocketAddr::from(([127, 0, 0, 1], env_u16("XP_E2E_XRAY_SS_SERVER_PORT")));
    let (target, echo) = spawn_tcp_echo();
    let candidate = password(&env_string("XP_E2E_SS_SERVER_PSK"), &psk_b64());
    assert_reference_tcp_rejected(server, &candidate, target).await;
    // The negative path must not be caused by a broken snapshot: the same server
    // accepts a published user PSK.
    let valid = password(
        &env_string("XP_E2E_SS_SERVER_PSK"),
        &env_string("XP_E2E_SS_USER2_PSK"),
    );
    timeout(
        REPLY_WAIT,
        reference_tcp_roundtrip(server, &valid, target, b"xray server control probe"),
    )
    .await
    .expect("Xray SS control roundtrip timed out")
    .expect("Xray SS control roundtrip");
    echo.abort();
}
