//! End-to-end activation checks for the native Hysteria2 listener.

use std::{
    net::{Ipv4Addr, SocketAddr},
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
    control::{
        Hysteria2HopRangeSnapshot, Hysteria2MasqueradeSnapshot, Hysteria2QuicSnapshot,
        ListenerSnapshot,
    },
    hysteria2::{Client, ClientConfig, UdpPacket},
};

use crate::{
    ListenerRuntime, hysteria2_listener::Hysteria2Server, ss2022_listener::start_self_test_sink,
    traffic::TrafficContext,
};

#[tokio::test]
async fn hysteria2_listener_relays_tcp_and_udp_after_userpass_auth() {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-test-{}-{}",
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
        Hysteria2Server::build(
            &listener,
            &users,
            &memberships,
            traffic.clone(),
            Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
            udp,
        )
        .expect("server"),
    );
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 12345));
    assert!(server.authenticate("alice:secret", peer).is_some());
    assert!(server.authenticate("alice:secret", peer).is_some());
    let runtime = Arc::new(ListenerRuntime::default());
    assert!(runtime.register(bind, &[crate::Transport::Udp]));
    let stop = runtime
        .bound
        .lock()
        .expect("runtime lock")
        .get(&(crate::Transport::Udp, bind))
        .cloned()
        .expect("stop token");
    let manager = GenerationManager::new();
    let serving = tokio::spawn(server.clone().serve(stop, runtime.clone(), bind, manager));

    let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");
    let client = Client::connect(
        ClientConfig {
            server: bind,
            server_name: "localhost".to_string(),
            cert_pin_sha256: Some(pin.clone()),
            allow_insecure: false,
            self_test: true,
            obfs_password: None,
        },
        "alice:secret",
    )
    .await
    .expect("client connect");

    let mut stream = client
        .open_tcp(&sink.to_string())
        .await
        .expect("TCP relay open");
    stream.write_all(b"hysteria2 tcp").await.expect("TCP write");
    let mut echoed = [0u8; 13];
    stream.read_exact(&mut echoed).await.expect("TCP read");
    assert_eq!(&echoed, b"hysteria2 tcp");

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
            session_id: 9,
            packet_id: 0,
            fragment_id: 0,
            fragment_count: 1,
            address: echo_address.to_string(),
            payload: b"hysteria2 udp".to_vec(),
        })
        .expect("UDP send");
    let response = tokio::time::timeout(Duration::from_secs(2), client.recv_udp())
        .await
        .expect("UDP timeout")
        .expect("UDP response");
    assert_eq!(response.payload, b"hysteria2 udp");
    echo_task.await.expect("UDP echo task");

    let attributed = Client::connect(
        ClientConfig {
            server: bind,
            server_name: "localhost".to_string(),
            cert_pin_sha256: Some(pin.clone()),
            allow_insecure: false,
            self_test: false,
            obfs_password: None,
        },
        "alice:secret",
    )
    .await
    .expect("attributed client connect");
    let mut stream = attributed
        .open_tcp(&sink.to_string())
        .await
        .expect("attributed TCP open");
    stream.write_all(b"quota").await.expect("attributed write");
    let mut echoed = [0u8; 5];
    stream
        .read_exact(&mut echoed)
        .await
        .expect("attributed read");
    assert!(
        traffic
            .membership_stats()
            .iter()
            .any(|stat| stat.uplink_total > 0)
    );
    attributed.close().await;

    client.close().await;
    assert!(runtime.stop_all().await);
    serving.await.expect("listener task");
    sink_task.abort();
    let _ = std::fs::remove_dir_all(&directory);
}

/// Interop gate against the official Hysteria2 client.
///
/// Set `HYSTERIA_BIN` to the official `hysteria` binary path to run it.
#[tokio::test]
async fn official_hysteria2_client_relays_tcp() {
    let Ok(binary) = std::env::var("HYSTERIA_BIN") else {
        return;
    };
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-official-{}-{}",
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
    let obfs_password = "official-interop-obfs";
    let use_obfs = std::env::var("HYSTERIA_OBFS").is_ok();
    let listener = ListenerSnapshot::Hysteria2 {
        bind: bind.to_string(),
        endpoint_id: "endpoint".to_string(),
        cert_path: cert_path.to_string_lossy().into_owned(),
        key_path: key_path.to_string_lossy().into_owned(),
        cert_pin_sha256: Some(pin),
        obfs_password: use_obfs.then(|| obfs_password.to_string()),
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
        Hysteria2Server::build(
            &listener,
            &users,
            &memberships,
            traffic,
            Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
            udp,
        )
        .expect("server"),
    );
    let runtime = Arc::new(ListenerRuntime::default());
    assert!(runtime.register(bind, &[crate::Transport::Udp]));
    let stop = runtime
        .bound
        .lock()
        .expect("runtime lock")
        .get(&(crate::Transport::Udp, bind))
        .cloned()
        .expect("stop token");
    let manager = GenerationManager::new();
    let serving = tokio::spawn(server.clone().serve(stop, runtime.clone(), bind, manager));

    let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");
    let forward_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("forward bind")
        .local_addr()
        .expect("forward address")
        .port();
    let udp_forward_port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("UDP forward bind")
        .local_addr()
        .expect("UDP forward address")
        .port();
    let udp_echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP echo bind");
    let udp_echo_address = udp_echo.local_addr().expect("UDP echo address");
    let udp_echo_task = tokio::spawn(async move {
        let mut buffer = [0u8; 2048];
        loop {
            let Ok((read, peer)) = udp_echo.recv_from(&mut buffer).await else {
                break;
            };
            let _ = udp_echo.send_to(&buffer[..read], peer).await;
        }
    });
    let config_path = directory.join("client.yaml");
    let obfs = if use_obfs {
        format!("obfs:\n  type: salamander\n  salamander:\n    password: {obfs_password}\n")
    } else {
        String::new()
    };
    let config = format!(
        concat!(
            "server: {bind}\n",
            "auth: alice:secret\n",
            "tls:\n  insecure: true\n",
            "{obfs}",
            "tcpForwarding:\n  - listen: 127.0.0.1:{forward_port}\n    remote: {sink}\n",
            "udpForwarding:\n  - listen: 127.0.0.1:{udp_forward_port}\n",
            "    remote: {udp_echo_address}\n"
        ),
        bind = bind,
        obfs = obfs,
        forward_port = forward_port,
        sink = sink,
        udp_forward_port = udp_forward_port,
        udp_echo_address = udp_echo_address
    );
    std::fs::write(&config_path, config).expect("client config");
    let mut child = std::process::Command::new(&binary)
        .arg("client")
        .arg("-c")
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn official client");
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", forward_port))
            .await
            .is_ok()
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("client output");
            panic!(
                "official client did not open its forwarding listener: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", forward_port))
        .await
        .expect("forward connect");
    let payload = b"official hysteria2 interop";
    stream.write_all(payload).await.expect("forward write");
    let mut echoed = vec![0u8; payload.len()];
    stream.read_exact(&mut echoed).await.expect("forward read");
    assert_eq!(&echoed, payload);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let udp_client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP client bind");
    udp_client
        .send_to(b"official hysteria2 udp", ("127.0.0.1", udp_forward_port))
        .await
        .expect("UDP forward send");
    let mut udp_echoed = [0u8; 64];
    let (read, _) = tokio::time::timeout(
        Duration::from_secs(2),
        udp_client.recv_from(&mut udp_echoed),
    )
    .await
    .expect("UDP forward timeout")
    .expect("UDP forward receive");
    assert_eq!(&udp_echoed[..read], b"official hysteria2 udp");
    let _ = child.kill();
    let _ = child.wait();
    sink_task.abort();
    udp_echo_task.abort();
    assert!(runtime.stop_all().await);
    serving.await.expect("listener task");
    let _ = std::fs::remove_dir_all(&directory);
}

/// Interop gate for the native client against the official Hysteria2 server.
#[tokio::test]
async fn native_client_reaches_official_server() {
    let Ok(binary) = std::env::var("HYSTERIA_BIN") else {
        return;
    };
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-reverse-{}-{}",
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
    let obfs_password = "reverse-interop-obfs";
    let config_path = directory.join("server.yaml");
    let config = format!(
        concat!(
            "listen: 127.0.0.1:{port}\n",
            "tls:\n  cert: {cert_path}\n  key: {key_path}\n",
            "auth:\n  type: userpass\n  userpass:\n    alice: secret\n",
            "obfs:\n  type: salamander\n  salamander:\n    password: {obfs_password}\n"
        ),
        port = port,
        cert_path = cert_path.display(),
        key_path = key_path.display(),
        obfs_password = obfs_password
    );
    std::fs::write(&config_path, config).expect("server config");
    let mut child = std::process::Command::new(&binary)
        .arg("server")
        .arg("-c")
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn official server");
    let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let client = loop {
        match Client::connect(
            ClientConfig {
                server: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                server_name: "localhost".to_string(),
                cert_pin_sha256: Some(pin.clone()),
                allow_insecure: false,
                self_test: false,
                obfs_password: Some(obfs_password.to_string()),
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
                let output = child.wait_with_output().expect("server output");
                panic!(
                    "native client could not reach the official server: {error}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    };
    let mut stream = client
        .open_tcp(&sink.to_string())
        .await
        .expect("native TCP open");
    stream
        .write_all(b"native to official")
        .await
        .expect("native write");
    let mut echoed = [0u8; 18];
    stream.read_exact(&mut echoed).await.expect("native read");
    assert_eq!(&echoed, b"native to official");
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
            session_id: 11,
            packet_id: 0,
            fragment_id: 0,
            fragment_count: 1,
            address: echo_address.to_string(),
            payload: b"native udp".to_vec(),
        })
        .expect("native UDP send");
    let response = tokio::time::timeout(Duration::from_secs(2), client.recv_udp())
        .await
        .expect("native UDP timeout")
        .expect("native UDP response");
    assert_eq!(response.payload, b"native udp");
    echo_task.await.expect("UDP echo task");
    client.close().await;
    let _ = child.kill();
    let _ = child.wait();
    sink_task.abort();
    let _ = std::fs::remove_dir_all(&directory);
}

#[tokio::test]
async fn hysteria2_listener_serves_a_port_outside_the_primary_bind() {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-hop-{}-{}",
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

    let (base, hop) = {
        let mut chosen = None;
        for _ in 0..50 {
            let first = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("probe bind");
            let port = first.local_addr().expect("probe addr").port();
            if let Ok(second) = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port + 1)) {
                drop(second);
                chosen = Some((port, port + 1));
                break;
            }
            drop(first);
        }
        chosen.expect("contiguous UDP ports")
    };
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, base))
        .await
        .expect("primary UDP bind");
    let listener = ListenerSnapshot::Hysteria2 {
        bind: format!("127.0.0.1:{base}"),
        endpoint_id: "endpoint".to_string(),
        cert_path: cert_path.to_string_lossy().into_owned(),
        key_path: key_path.to_string_lossy().into_owned(),
        cert_pin_sha256: Some(pin.clone()),
        obfs_password: None,
        bandwidth: None,
        congestion: Default::default(),
        masquerade: Hysteria2MasqueradeSnapshot::NotFound,
        hop_range: Some(Hysteria2HopRangeSnapshot {
            start: base,
            end: hop,
        }),
        udp_enabled: false,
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
        Hysteria2Server::build(
            &listener,
            &users,
            &memberships,
            traffic,
            Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
            udp,
        )
        .expect("server"),
    );
    let runtime = Arc::new(ListenerRuntime::default());
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, base));
    assert!(runtime.register(bind, &[crate::Transport::Udp]));
    let stop = runtime
        .bound
        .lock()
        .expect("runtime lock")
        .get(&(crate::Transport::Udp, bind))
        .cloned()
        .expect("stop token");
    let manager = GenerationManager::new();
    let serving = tokio::spawn(server.clone().serve(stop, runtime.clone(), bind, manager));

    let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");
    let client = Client::connect(
        ClientConfig {
            server: SocketAddr::from((Ipv4Addr::LOCALHOST, hop)),
            server_name: "localhost".to_string(),
            cert_pin_sha256: Some(pin),
            allow_insecure: false,
            self_test: false,
            obfs_password: None,
        },
        "alice:secret",
    )
    .await
    .expect("client connect on hop port");
    let mut stream = client
        .open_tcp(&sink.to_string())
        .await
        .expect("TCP relay open");
    stream.write_all(b"hop").await.expect("TCP write");
    let mut echoed = [0u8; 3];
    stream.read_exact(&mut echoed).await.expect("TCP read");
    assert_eq!(&echoed, b"hop");
    client.close().await;
    assert!(runtime.stop_all().await);
    serving.await.expect("listener task");
    sink_task.abort();
    let _ = std::fs::remove_dir_all(&directory);
}

/// Membership admission keys on the canonical user id while HTTP/3 `userpass`
/// names are case-insensitive, so a real ULID must still authenticate.
#[tokio::test]
async fn hysteria2_admits_a_canonical_uppercase_user_id() {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-ulid-test-{}-{}",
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

    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP bind");
    let bind = udp.local_addr().expect("UDP address");
    let listener = ListenerSnapshot::Hysteria2 {
        bind: bind.to_string(),
        endpoint_id: "endpoint".to_string(),
        cert_path: cert_path.to_string_lossy().into_owned(),
        key_path: key_path.to_string_lossy().into_owned(),
        cert_pin_sha256: None,
        obfs_password: None,
        bandwidth: None,
        congestion: Default::default(),
        masquerade: Hysteria2MasqueradeSnapshot::NotFound,
        hop_range: None,
        udp_enabled: true,
        quic: Hysteria2QuicSnapshot::default(),
    };

    let user_id = "01KF87G9HK0Y9F6RHNEY5ZKYWD";
    let users = vec![UserSnapshot {
        uuid: "user".to_string(),
        user_id: user_id.to_string(),
        ss2022_psk_b64: None,
        hysteria2_password: Some("secret".to_string()),
    }];
    let memberships = vec![MembershipRef {
        user_id: user_id.to_string(),
        endpoint_id: "endpoint".to_string(),
    }];
    let traffic = Arc::new(TrafficContext::fresh());
    traffic.sync_memberships(&[(user_id.to_string(), "endpoint".to_string())]);
    let server = Hysteria2Server::build(
        &listener,
        &users,
        &memberships,
        traffic,
        Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
        udp,
    )
    .expect("server");

    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 12345));
    assert!(
        server
            .authenticate(&format!("{user_id}:secret"), peer)
            .is_some(),
        "the canonical uppercase user id must pass membership admission"
    );
    assert!(
        server
            .authenticate(&format!("{}:secret", user_id.to_ascii_lowercase()), peer)
            .is_some(),
        "userpass names are case-insensitive"
    );
    assert!(
        server
            .authenticate(&format!("{user_id}:wrong"), peer)
            .is_none(),
        "a wrong password must still be rejected"
    );
}

/// A refused relay target must surface as `TargetRejected` and leave the shared QUIC client
/// in the pool, so the next flow reuses the tunnel instead of redialing it.
#[tokio::test]
async fn pool_maps_refused_hysteria2_target_to_target_rejected_and_keeps_tunnel() {
    use xp_transport::{DialOptions, Hysteria2Spec, Pool, Target, TransportError, TransportSpec};

    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .expect("self-signed certificate");
    let directory = std::env::temp_dir().join(format!(
        "xp-hysteria2-pool-test-{}-{}",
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
        Hysteria2Server::build(
            &listener,
            &users,
            &memberships,
            traffic,
            Arc::new(crate::vlan_hub::VlanHubRegistry::new()),
            udp,
        )
        .expect("server"),
    );
    let runtime = Arc::new(ListenerRuntime::default());
    assert!(runtime.register(bind, &[crate::Transport::Udp]));
    let stop = runtime
        .bound
        .lock()
        .expect("runtime lock")
        .get(&(crate::Transport::Udp, bind))
        .cloned()
        .expect("stop token");
    let manager = GenerationManager::new();
    let serving = tokio::spawn(server.clone().serve(stop, runtime.clone(), bind, manager));

    let refused = {
        let probe = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("probe bind");
        let port = probe.local_addr().expect("probe addr").port();
        drop(probe);
        port
    };
    let (sink, sink_task) = start_self_test_sink().await.expect("TCP sink");

    let pool = Pool::new(
        TransportSpec::Hysteria2(Hysteria2Spec {
            remote: bind,
            server_name: "localhost".to_string(),
            auth: "alice:secret".to_string(),
            cert_pin_sha256: Some(pin),
            obfs_password: None,
            allow_insecure: false,
        }),
        DialOptions::default(),
    )
    .expect("pool");

    let rejected = pool
        .connect(&Target::new("127.0.0.1", refused))
        .await
        .err()
        .expect("refused target must fail");
    assert!(
        matches!(rejected, TransportError::TargetRejected(_)),
        "unexpected error: {rejected:?}"
    );

    // The tunnel is healthy: the very next flow succeeds without a reconnect cooldown.
    let mut flow = pool
        .connect(&Target::new("127.0.0.1", sink.port()))
        .await
        .expect("flow after a rejected target");
    flow.write_all(b"after reject").await.expect("write");
    let mut echoed = [0u8; 12];
    flow.read_exact(&mut echoed).await.expect("read");
    assert_eq!(&echoed, b"after reject");

    drop(flow);
    assert!(runtime.stop_all().await);
    serving.await.expect("listener task");
    sink_task.abort();
    let _ = std::fs::remove_dir_all(&directory);
}
