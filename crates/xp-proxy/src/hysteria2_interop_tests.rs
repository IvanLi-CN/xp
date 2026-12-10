//! External-client interop gates for the native Hysteria2 listener.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
};
use xp_proxy_core::{
    GenerationManager, MembershipRef, UserSnapshot,
    control::{Hysteria2MasqueradeSnapshot, Hysteria2QuicSnapshot, ListenerSnapshot},
    hysteria2::{Client, ClientConfig, UdpPacket},
};

use crate::{
    ListenerRuntime, hysteria2_listener::Hysteria2Server, ss2022_listener::start_self_test_sink,
    traffic::TrafficContext,
};

struct InteropServer {
    bind: SocketAddr,
    directory: PathBuf,
    runtime: Arc<ListenerRuntime>,
    serving: tokio::task::JoinHandle<()>,
    sink: SocketAddr,
    sink_task: tokio::task::JoinHandle<()>,
}

impl InteropServer {
    async fn start() -> Self {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("self-signed certificate");
        let directory = std::env::temp_dir().join(format!(
            "xp-hysteria2-client-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("test directory");
        let cert_path = directory.join("cert.pem");
        let key_path = directory.join("key.pem");
        std::fs::write(&cert_path, certified.cert.pem()).expect("certificate");
        std::fs::write(&key_path, certified.signing_key.serialize_pem()).expect("key");
        let pin = hex::encode(Sha256::digest(certified.cert.der()));
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("UDP bind");
        let bind = udp.local_addr().expect("UDP address");
        let listener = ListenerSnapshot::Hysteria2 {
            bind: bind.to_string(),
            endpoint_id: "endpoint".to_string(),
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
        };
        let users = vec![UserSnapshot {
            uuid: "user".to_string(),
            user_id: "alice".to_string(),
            ss2022_psk_b64: None,
            hysteria2_password: Some("secret".to_string()),
        }];
        let memberships = vec![MembershipRef {
            user_id: "alice".to_string(),
            endpoint_id: "endpoint".to_string(),
        }];
        let traffic = Arc::new(TrafficContext::fresh());
        traffic.sync_memberships(&[("alice".to_string(), "endpoint".to_string())]);
        let server = Arc::new(
            Hysteria2Server::build(&listener, &users, &memberships, traffic, udp).expect("server"),
        );
        let runtime = Arc::new(ListenerRuntime::default());
        assert!(runtime.register(bind));
        let stop = runtime
            .bound
            .lock()
            .expect("runtime lock")
            .get(&bind)
            .cloned()
            .expect("stop token");
        let manager = GenerationManager::new();
        let serving = tokio::spawn(server.clone().serve(stop, runtime.clone(), bind, manager));
        let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");
        Self {
            bind,
            directory,
            runtime,
            serving,
            sink,
            sink_task,
        }
    }

    async fn stop(self) {
        assert!(self.runtime.stop_all().await);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.serving).await;
        self.sink_task.abort();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

async fn socks5_connect(
    proxy: SocketAddr,
    target: SocketAddr,
) -> std::io::Result<tokio::net::TcpStream> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(proxy).await?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).await?;
    if greeting != [5, 0] {
        return Err(std::io::Error::other("SOCKS greeting rejected"));
    }
    let port = target.port().to_be_bytes();
    let ip = match target.ip() {
        std::net::IpAddr::V4(ip) => ip.octets(),
        std::net::IpAddr::V6(_) => {
            return Err(std::io::Error::other("IPv4 sink expected"));
        }
    };
    let mut request = vec![5, 1, 0, 1];
    request.extend_from_slice(&ip);
    request.extend_from_slice(&port);
    stream.write_all(&request).await?;
    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await?;
    if reply[1] != 0 {
        return Err(std::io::Error::other("SOCKS request rejected"));
    }
    Ok(stream)
}

async fn socks5_echo(proxy: SocketAddr, target: SocketAddr, payload: &[u8]) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = socks5_connect(proxy, target).await?;
    stream.write_all(payload).await?;
    let mut echoed = vec![0u8; payload.len()];
    stream.read_exact(&mut echoed).await?;
    if echoed != payload {
        return Err(std::io::Error::other("SOCKS echo mismatch"));
    }
    Ok(())
}

async fn socks5_echo_with_retry(proxy: SocketAddr, target: SocketAddr, payload: &[u8]) {
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        match socks5_echo(proxy, target, payload).await {
            Ok(()) => return,
            Err(error) if std::time::Instant::now() < deadline => {
                let _ = error;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => panic!("SOCKS relay failed: {error}"),
        }
    }
}

/// Interop gate for the sing-box Hysteria2 client.
#[tokio::test]
async fn sing_box_client_relays_tcp() {
    let Ok(binary) = std::env::var("SING_BOX_BIN") else {
        return;
    };
    let server = InteropServer::start().await;
    let proxy_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("proxy port")
        .local_addr()
        .expect("proxy address")
        .port();
    let config = serde_json::json!({
        "log": { "level": "error" },
        "inbounds": [{
            "type": "mixed",
            "listen": "127.0.0.1",
            "listen_port": proxy_port
        }],
        "outbounds": [{
            "type": "hysteria2",
            "server": "127.0.0.1",
            "server_port": server.bind.port(),
            "password": "alice:secret",
            "up_mbps": 100,
            "down_mbps": 100,
            "tls": {
                "enabled": true,
                "server_name": "localhost",
                "insecure": true
            }
        }]
    });
    let config_path = server.directory.join("sing-box.json");
    std::fs::write(&config_path, config.to_string()).expect("sing-box config");
    let mut child = std::process::Command::new(&binary)
        .arg("run")
        .arg("-c")
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sing-box");
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .is_err()
    {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("sing-box output");
            panic!(
                "sing-box did not open its proxy: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    socks5_echo_with_retry(
        SocketAddr::from((Ipv4Addr::LOCALHOST, proxy_port)),
        server.sink,
        b"sing-box hysteria2 interop",
    )
    .await;
    let _ = child.kill();
    let _ = child.wait();
    server.stop().await;
}

/// Interop gate for the Mihomo Hysteria2 client.
#[tokio::test]
async fn mihomo_client_relays_tcp() {
    let Ok(binary) = std::env::var("MIHOMO_BIN") else {
        return;
    };
    let server = InteropServer::start().await;
    let proxy_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("proxy port")
        .local_addr()
        .expect("proxy address")
        .port();
    let config = format!(
        concat!(
            "mixed-port: {proxy_port}\n",
            "allow-lan: false\n",
            "mode: rule\n",
            "log-level: silent\n",
            "proxies:\n",
            "  - name: hy2\n",
            "    type: hysteria2\n",
            "    server: 127.0.0.1\n",
            "    port: {server_port}\n",
            "    password: alice:secret\n",
            "    sni: localhost\n",
            "    skip-cert-verify: true\n",
            "    up: 100 Mbps\n",
            "    down: 100 Mbps\n",
            "proxy-groups:\n",
            "  - name: PROXY\n",
            "    type: select\n",
            "    proxies: [hy2]\n",
            "rules:\n",
            "  - MATCH,PROXY\n"
        ),
        proxy_port = proxy_port,
        server_port = server.bind.port()
    );
    let config_path = server.directory.join("mihomo.yaml");
    std::fs::write(&config_path, config).expect("mihomo config");
    let mut child = std::process::Command::new(&binary)
        .arg("-f")
        .arg(&config_path)
        .arg("-d")
        .arg(&server.directory)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn mihomo");
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while tokio::net::TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .is_err()
    {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("mihomo output");
            panic!(
                "mihomo did not open its proxy: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    socks5_echo_with_retry(
        SocketAddr::from((Ipv4Addr::LOCALHOST, proxy_port)),
        server.sink,
        b"mihomo hysteria2 interop",
    )
    .await;
    let _ = child.kill();
    let _ = child.wait();
    server.stop().await;
}

/// Interop gate for the shoes Hysteria2 server.
#[tokio::test]
async fn native_client_reaches_shoes_server() {
    let Ok(binary) = std::env::var("SHOES_BIN") else {
        return;
    };
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-shoes-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&directory).expect("test directory");
    let cert_path = directory.join("cert.pem");
    let key_path = directory.join("key.pem");
    std::fs::write(&cert_path, certified.cert.pem()).expect("certificate");
    std::fs::write(&key_path, certified.signing_key.serialize_pem()).expect("key");
    let pin = hex::encode(Sha256::digest(certified.cert.der()));
    let port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("server port bind")
        .local_addr()
        .expect("server port")
        .port();
    let config = format!(
        concat!(
            "- address: \"127.0.0.1:{port}\"\n",
            "  transport: quic\n",
            "  quic_settings:\n",
            "    cert: {cert_path}\n",
            "    key: {key_path}\n",
            "    alpn_protocols: [h3]\n",
            "  protocol:\n",
            "    type: hysteria2\n",
            "    password: \"alice:secret\"\n",
            "    udp_enabled: true\n"
        ),
        port = port,
        cert_path = cert_path.display(),
        key_path = key_path.display()
    );
    let config_path = directory.join("shoes.yaml");
    std::fs::write(&config_path, config).expect("shoes config");
    let mut child = std::process::Command::new(&binary)
        .arg("--no-reload")
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn shoes");
    let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let client = loop {
        match Client::connect(
            ClientConfig {
                server: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                server_name: "localhost".to_string(),
                cert_pin_sha256: Some(pin.clone()),
                allow_insecure: false,
                self_test: false,
                obfs_password: None,
            },
            "alice:secret",
        )
        .await
        {
            Ok(client) => break client,
            Err(error) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = error;
            }
            Err(error) => {
                let _ = child.kill();
                let output = child.wait_with_output().expect("shoes output");
                panic!(
                    "native client could not reach shoes: {error}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    };
    let mut stream = client
        .open_tcp(&sink.to_string())
        .await
        .expect("shoes TCP open");
    stream
        .write_all(b"native to shoes")
        .await
        .expect("shoes write");
    let mut echoed = [0u8; 15];
    stream.read_exact(&mut echoed).await.expect("shoes read");
    assert_eq!(&echoed, b"native to shoes");
    let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP echo bind");
    let echo_address = echo.local_addr().expect("UDP echo address");
    let echo_task = tokio::spawn(async move {
        let mut buffer = [0u8; 2048];
        let Ok((read, peer)) = echo.recv_from(&mut buffer).await else {
            return;
        };
        let _ = echo.send_to(&buffer[..read], peer).await;
    });
    client
        .send_udp(&UdpPacket {
            session_id: 13,
            packet_id: 0,
            fragment_id: 0,
            fragment_count: 1,
            address: echo_address.to_string(),
            payload: b"native shoes udp".to_vec(),
        })
        .expect("shoes UDP send");
    let response = tokio::time::timeout(Duration::from_secs(2), client.recv_udp())
        .await
        .expect("shoes UDP timeout")
        .expect("shoes UDP response");
    assert_eq!(response.payload, b"native shoes udp");
    echo_task.await.expect("UDP echo task");
    client.close().await;
    let _ = child.kill();
    let _ = child.wait();
    sink_task.abort();
    let _ = std::fs::remove_dir_all(&directory);
}

/// Interop gate for the rsteria2 Hysteria2 client library.
#[tokio::test]
async fn rsteria2_client_relays_tcp() {
    let server = InteropServer::start().await;
    let config = rsteria2::Config {
        server_addr: server.bind.to_string(),
        server_name: "localhost".to_string(),
        auth: "alice:secret".to_string(),
        insecure: true,
        fast_open: false,
        ..Default::default()
    };
    let client = rsteria2::connect(&config).await.expect("rsteria2 connect");
    let mut stream = client
        .tcp_connect(&server.sink.to_string())
        .await
        .expect("rsteria2 TCP open");
    let payload = b"rsteria2 hysteria2 interop";
    stream.write_all(payload).await.expect("rsteria2 write");
    let mut echoed = vec![0u8; payload.len()];
    stream.read_exact(&mut echoed).await.expect("rsteria2 read");
    assert_eq!(&echoed, payload);
    server.stop().await;
}
