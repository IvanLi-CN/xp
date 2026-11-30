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

use std::{
    net::{Ipv4Addr, SocketAddr},
    process::Command,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream, UdpSocket},
    time::timeout,
};

use xp_proxy_core::ss2022::{
    ClientConfig, ReplayCache, ServerConfig, ServerUser, SsAddress, connect_tcp,
    decode_udp_request, decode_udp_response_with_control, encode_udp_request,
};

use harness::{
    ENDPOINT_ID, ProxyFixture, REPLY_WAIT, assert_reference_tcp_rejected, password, psk_b64,
    psk_bytes, reference_tcp_roundtrip, snapshot_v3, spawn_tcp_echo, spawn_udp_echo,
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

fn native_client(server_psk_b64: &str, user_psk_b64: &str) -> ClientConfig {
    ClientConfig {
        server_psk: psk_bytes(server_psk_b64),
        user_psk: psk_bytes(user_psk_b64),
    }
}

/// TCP echo through our own SS2022 client against the reference Xray server.
async fn native_tcp_roundtrip(
    server: SocketAddr,
    client: &ClientConfig,
    target: SocketAddr,
    payload: &[u8],
) -> Result<(), String> {
    let stream = TcpStream::connect(server)
        .await
        .map_err(|error| format!("connect the reference Xray server: {error}"))?;
    let mut session = connect_tcp(stream, client, &SsAddress::Ip(target))
        .await
        .map_err(|error| format!("native SS2022 handshake: {error}"))?;
    let first = payload.len().min(1024);
    session
        .write_all(&payload[..first])
        .await
        .map_err(|error| format!("write the first native chunk: {error}"))?;
    session
        .write_all(&payload[first..])
        .await
        .map_err(|error| format!("write the remaining native payload: {error}"))?;
    session
        .flush()
        .await
        .map_err(|error| format!("flush the native payload: {error}"))?;
    let mut echo = vec![0u8; payload.len()];
    session
        .read_exact(&mut echo)
        .await
        .map_err(|error| format!("read the native echo: {error}"))?;
    assert_eq!(echo, payload, "native client echo differs");
    session
        .shutdown()
        .await
        .map_err(|error| format!("shut down the native session: {error}"))?;
    Ok(())
}

/// One UDP echo through our own SS2022 client against the reference Xray server.
async fn native_udp_roundtrip(
    server: SocketAddr,
    client: &ClientConfig,
    target: SocketAddr,
    payload: &[u8],
) -> Result<(), String> {
    let socket = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| format!("bind the native UDP client: {error}"))?;
    let request = encode_udp_request(client, &SsAddress::Ip(target), payload)
        .map_err(|error| format!("encode the native UDP request: {error}"))?;
    let mut probe = request.clone();
    let decoded = decode_udp_request(
        &ServerConfig {
            server_psk: client.server_psk,
            users: vec![ServerUser {
                user_id: "native-client".to_string(),
                psk: client.user_psk,
            }],
        },
        &ReplayCache::new(8, Duration::from_secs(1)),
        &mut probe,
    )
    .map_err(|error| format!("decode the locally encoded UDP request: {error}"))?;
    socket
        .send_to(&request, server)
        .await
        .map_err(|error| format!("send the native UDP request: {error}"))?;
    let mut buffer = vec![0u8; 65_535];
    let (length, _) = socket
        .recv_from(&mut buffer)
        .await
        .map_err(|error| format!("receive the native UDP response: {error}"))?;
    let (_address, echo, control) = decode_udp_response_with_control(client, &mut buffer[..length])
        .map_err(|error| format!("decode the native UDP response: {error}"))?;
    if control.client_session_id != decoded.client_session_id {
        return Err(format!(
            "native UDP response echoed session {} instead of {}",
            control.client_session_id, decoded.client_session_id
        ));
    }
    if echo != payload {
        return Err(format!("native UDP echo differs ({} bytes)", echo.len()));
    }
    Ok(())
}

/// One SOCKS5 UDP-associate roundtrip through a reference client's SOCKS inbound.
///
/// The control connection carries the association and must stay open for the
/// lifetime of the exchange, so it stays in scope until the reply is decoded.
async fn socks5_udp_roundtrip(
    socks_port: u16,
    target: SocketAddr,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let SocketAddr::V4(target) = target else {
        return Err("the SOCKS5 UDP helper only encodes IPv4 targets".to_string());
    };
    let mut control = TcpStream::connect(("127.0.0.1", socks_port))
        .await
        .map_err(|error| format!("connect the SOCKS5 inbound: {error}"))?;
    control
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(|error| format!("write the SOCKS5 greeting: {error}"))?;
    let mut method = [0u8; 2];
    control
        .read_exact(&mut method)
        .await
        .map_err(|error| format!("read the SOCKS5 method: {error}"))?;
    if method != [0x05, 0x00] {
        return Err(format!("SOCKS5 inbound chose {method:02x?}, want no-auth"));
    }
    control
        .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|error| format!("request the SOCKS5 UDP association: {error}"))?;
    let mut reply = [0u8; 4];
    control
        .read_exact(&mut reply)
        .await
        .map_err(|error| format!("read the SOCKS5 UDP association reply: {error}"))?;
    if reply[..2] != [0x05, 0x00] {
        return Err(format!("SOCKS5 UDP associate failed: {reply:02x?}"));
    }
    if reply[3] != 0x01 {
        return Err(format!(
            "SOCKS5 UDP associate bound address family {:#04x}",
            reply[3]
        ));
    }
    let mut bound_ip = [0u8; 4];
    control
        .read_exact(&mut bound_ip)
        .await
        .map_err(|error| format!("read the SOCKS5 UDP bound address: {error}"))?;
    let mut bound_port = [0u8; 2];
    control
        .read_exact(&mut bound_port)
        .await
        .map_err(|error| format!("read the SOCKS5 UDP bound port: {error}"))?;
    let bound_ip = Ipv4Addr::from(bound_ip);
    let relay = SocketAddr::from((
        if bound_ip.is_unspecified() {
            Ipv4Addr::LOCALHOST
        } else {
            bound_ip
        },
        u16::from_be_bytes(bound_port),
    ));

    let socket = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| format!("bind the SOCKS5 UDP client: {error}"))?;
    let mut frame = vec![0x00, 0x00, 0x00, 0x01];
    frame.extend_from_slice(&target.ip().octets());
    frame.extend_from_slice(&target.port().to_be_bytes());
    frame.extend_from_slice(payload);
    socket
        .send_to(&frame, relay)
        .await
        .map_err(|error| format!("send the SOCKS5 UDP datagram: {error}"))?;
    let mut response = vec![0u8; 65_535];
    let (length, _) = socket
        .recv_from(&mut response)
        .await
        .map_err(|error| format!("receive the SOCKS5 UDP reply: {error}"))?;
    if length < 4 {
        return Err("truncated SOCKS5 UDP reply".to_string());
    }
    if response[..2] != [0x00, 0x00] {
        return Err("SOCKS5 UDP reply has non-zero reserved bytes".to_string());
    }
    if response[2] != 0 {
        return Err("fragmented SOCKS5 UDP replies are unsupported".to_string());
    }
    let header_len = match response[3] {
        0x01 => 10,
        0x04 => 22,
        0x03 => {
            if length < 5 {
                return Err("truncated SOCKS5 UDP domain reply".to_string());
            }
            4 + 1 + response[4] as usize + 2
        }
        atyp => {
            return Err(format!(
                "unsupported SOCKS5 UDP reply address type {atyp:#04x}"
            ));
        }
    };
    if length < header_len {
        return Err("truncated SOCKS5 UDP reply".to_string());
    }
    Ok(response[header_len..length].to_vec())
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

    let (udp_target, udp_echo) = spawn_udp_echo().await;
    let udp_payload = b"xray socks5 udp echo through the native listener";
    let reply = timeout(
        REPLY_WAIT * 2,
        socks5_udp_roundtrip(env_u16("XP_E2E_XRAY_CLIENT_SOCKS"), udp_target, udp_payload),
    )
    .await
    .expect("Xray SOCKS5 UDP roundtrip timed out")
    .expect("Xray SOCKS5 UDP roundtrip");
    assert_eq!(reply, udp_payload);
    udp_echo.abort();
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

    let (udp_target, udp_echo) = spawn_udp_echo().await;
    let udp_payload = b"mihomo socks5 udp echo through the native listener";
    let reply = timeout(
        REPLY_WAIT * 2,
        socks5_udp_roundtrip(env_u16("XP_E2E_MIHOMO_MIXED_PORT"), udp_target, udp_payload),
    )
    .await
    .expect("Mihomo SOCKS5 UDP roundtrip timed out")
    .expect("Mihomo SOCKS5 UDP roundtrip");
    assert_eq!(reply, udp_payload);
    udp_echo.abort();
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
    let client = native_client(
        &env_string("XP_E2E_SS_SERVER_PSK"),
        &env_string("XP_E2E_SS_USER1_PSK"),
    );

    let (tcp_target, tcp_echo) = spawn_tcp_echo();
    let payload = vec![0x7Eu8; 256 * 1024];
    timeout(
        REPLY_WAIT * 2,
        native_tcp_roundtrip(server, &client, tcp_target, &payload),
    )
    .await
    .expect("Xray SS TCP roundtrip timed out")
    .expect("Xray SS TCP roundtrip");
    tcp_echo.abort();

    let (udp_target, udp_echo) = spawn_udp_echo().await;
    timeout(
        REPLY_WAIT,
        native_udp_roundtrip(server, &client, udp_target, b"xray ss2022 udp echo"),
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
