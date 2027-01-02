//! End-to-end coverage for the single global LAN sharing switch.
//!
//! Drives a real `ClientSession`, real system proxy and local inbound listeners, and a real
//! SS2022 upstream + HTTP origin. Proves that `allow_lan` controls both listener families
//! together, survives persistence, and actually admits LAN peers only while enabled.

use super::e2e_client_tests::{
    scratch_dir, spawn_http_origin, spawn_ss2022_server, ss_endpoint_named,
};
use crate::config::ClientIngressMode;
use crate::ingress_config::{ClientIngressConfig, LocalInboundConfig, LocalInboundTarget};
use crate::profile::ResourceProfile;
use crate::routing::RoutingMode;
use crate::session::ClientSession;
use crate::test_support::landing_group;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use xp_test_ports::free_ports;

fn is_private_lan(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_private()
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
}

fn validate_lan_ipv4(ip: Ipv4Addr) -> Result<Ipv4Addr, String> {
    if ip.is_loopback() || ip.is_link_local() || !is_private_lan(ip) {
        return Err(format!(
            "XP_E2E_LAN_IP {ip} must be a non-loopback private or CGNAT IPv4 address"
        ));
    }
    Ok(ip)
}

fn local_private_ipv4_interfaces() -> Vec<Ipv4Addr> {
    let mut interfaces = Vec::new();
    // Safety: `getifaddrs` returns a linked list valid until `freeifaddrs`.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return interfaces;
        }
        let mut current = list;
        while !current.is_null() {
            let ifa = &*current;
            let required_flags = (libc::IFF_UP | libc::IFF_RUNNING) as u32;
            if ifa.ifa_flags as u32 & required_flags != required_flags {
                current = ifa.ifa_next;
                continue;
            }
            if !ifa.ifa_addr.is_null() && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET {
                let sin = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if validate_lan_ipv4(ip).is_ok() {
                    interfaces.push(ip);
                }
            }
            current = ifa.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    interfaces
}

fn local_lan_ipv4() -> Result<Option<Ipv4Addr>, String> {
    let interfaces = local_private_ipv4_interfaces();
    if let Ok(raw) = std::env::var("XP_E2E_LAN_IP") {
        let ip = raw
            .trim()
            .parse::<Ipv4Addr>()
            .map_err(|err| format!("invalid XP_E2E_LAN_IP {raw:?}: {err}"))?;
        let ip = validate_lan_ipv4(ip)?;
        if !interfaces.contains(&ip) {
            return Err(format!(
                "XP_E2E_LAN_IP {ip} is not an active local private/CGNAT IPv4 interface"
            ));
        }
        return Ok(Some(ip));
    }
    Ok(interfaces.into_iter().next())
}

async fn proxied_get(addr: SocketAddr, origin_port: u16) -> io::Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    let req = format!(
        "CONNECT proxied.example:{origin_port} HTTP/1.1\r\n\
         Host: proxied.example:{origin_port}\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    let mut header = Vec::new();
    let mut byte = [0u8; 1];
    while !header.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "proxy closed before CONNECT response",
            ));
        }
        header.push(byte[0]);
        if header.len() > 4096 {
            return Err(io::Error::other("CONNECT response too large"));
        }
    }
    let head = String::from_utf8_lossy(&header);
    if !head.starts_with("HTTP/1.1 200") {
        return Err(io::Error::other(format!(
            "unexpected CONNECT response: {head}"
        )));
    }
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: proxied.example\r\nConnection: close\r\n\r\n")
        .await?;
    let mut body = String::new();
    stream.read_to_string(&mut body).await?;
    Ok(body)
}

async fn fetch_through(addr: SocketAddr, origin_port: u16) -> io::Result<String> {
    tokio::time::timeout(Duration::from_secs(5), proxied_get(addr, origin_port))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "proxy fetch timed out"))?
}

async fn assert_proxy_ok(addr: SocketAddr, origin_port: u16, expected: &str) {
    let body = fetch_through(addr, origin_port)
        .await
        .unwrap_or_else(|err| panic!("proxy fetch via {addr} failed: {err}"));
    assert!(
        body.ends_with(expected),
        "unexpected body via {addr}: {body}"
    );
}

async fn assert_lan_blocked(addr: SocketAddr) {
    match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr)).await {
        Ok(Err(_)) | Err(_) => {}
        Ok(Ok(_)) => panic!("LAN address {addr} unexpectedly accepted a TCP connection"),
    }
}

#[tokio::test]
async fn global_lan_sharing_e2e_controls_system_proxy_and_local_inbounds() {
    // Missing LAN interfaces fail by default so CI cannot silently skip this coverage.
    // Local loopback-only shells may opt out with XP_E2E_ALLOW_NO_LAN=1.
    let lan_ip = match local_lan_ipv4() {
        Ok(Some(ip)) => ip,
        Ok(None) => {
            if std::env::var("XP_E2E_ALLOW_NO_LAN").is_ok_and(|value| value == "1") {
                eprintln!(
                    "skipping LAN sharing E2E: XP_E2E_ALLOW_NO_LAN=1 and no private LAN IPv4"
                );
                return;
            }
            panic!(
                "LAN sharing E2E requires a non-loopback private/CGNAT IPv4 interface; \
                 set XP_E2E_LAN_IP to an active local interface address or \
                 XP_E2E_ALLOW_NO_LAN=1 to skip"
            );
        }
        Err(err) => panic!("{err}"),
    };
    println!("LAN sharing E2E using LAN peer address {lan_ip}");

    let dir = scratch_dir("global-lan");
    let (origin_a, origin_a_task) = spawn_http_origin(b"entry-a").await;
    let (origin_b, origin_b_task) = spawn_http_origin(b"entry-b").await;
    let (ss_a, ss_a_task) = spawn_ss2022_server(Some(origin_a)).await;
    let (ss_b, ss_b_task) = spawn_ss2022_server(Some(origin_b)).await;
    let [sys_port, port_a, port_b, port_c] = free_ports("0.0.0.0", 4)
        .try_into()
        .expect("exact port count");
    let origin_port = origin_a.port();

    let path = dir.join("config.json");
    let session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let mut cfg = session.config().clone();
    cfg.endpoints = vec![
        ss_endpoint_named("ep-e2e-a", "Local-A", ss_a),
        ss_endpoint_named("ep-e2e-b", "Local-B", ss_b),
    ];
    cfg.selected = "ep-e2e-a".to_owned();
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec!["DOMAIN-SUFFIX,proxied.example,PROXY".to_owned()];
    cfg.routing.proxy_groups = vec![landing_group("🛬 Local", &["ep-e2e-b"])];
    cfg.ingress = Some(ClientIngressConfig {
        mode: ClientIngressMode::SystemProxy,
        mixed_listen: SocketAddr::from((Ipv4Addr::LOCALHOST, sys_port)),
        allow_lan: false,
        local_inbounds: vec![
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "ep-e2e-a".to_owned(),
                    name: "Local-A".to_owned(),
                },
                enabled: true,
                port: Some(port_a),
            },
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "ep-e2e-b".to_owned(),
                    name: "Local-B".to_owned(),
                },
                enabled: true,
                port: Some(port_b),
            },
            LocalInboundConfig {
                target: LocalInboundTarget::LandingGroup {
                    name: "🛬 Local".to_owned(),
                },
                enabled: true,
                port: Some(port_c),
            },
        ],
        ..Default::default()
    });
    crate::store::save(session.config_path(), &cfg).unwrap();
    drop(session);

    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let ports = [
        ("ap:ep-e2e-a", port_a),
        ("ap:ep-e2e-b", port_b),
        ("landing:🛬 Local", port_c),
    ];
    let expected = [
        (sys_port, "entry-a"),
        (port_a, "entry-a"),
        (port_b, "entry-b"),
        (port_c, "entry-b"),
    ];
    let loopback = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let lan = |port| SocketAddr::new(IpAddr::V4(lan_ip), port);

    // 1. Global LAN sharing off: every listener is loopback-only and LAN peers are refused.
    session.connect(None).await.expect("connect with LAN off");
    let view = session.snapshot_view(false);
    assert!(!view.allow_lan);
    assert!(
        session
            .active_local_proxy_addr()
            .expect("system proxy addr")
            .ip()
            .is_loopback()
    );
    for (key, port) in ports {
        let entry = view
            .local_inbounds
            .iter()
            .find(|entry| entry.key == key)
            .expect("local inbound view");
        assert_eq!(entry.listening_addr, format!("127.0.0.1:{port}"));
    }
    for (port, body) in expected {
        assert_proxy_ok(loopback(port), origin_port, body).await;
        assert_lan_blocked(lan(port)).await;
    }
    assert!(session.snapshot_view(false).metrics.proxy_flows >= 4);

    // 2. One switch turns both listener families into wildcard listeners and persists.
    session.disconnect().await;
    let mixed_port = session.mixed_listen().port();
    session
        .apply_mixed_listen_config(mixed_port, true)
        .await
        .expect("enable LAN sharing");
    assert!(session.allow_lan());
    let persisted = std::fs::read_to_string(&path).expect("read persisted config");
    let persisted_json: serde_json::Value =
        serde_json::from_str(&persisted).expect("persisted config JSON");
    assert_eq!(persisted_json["ingress"]["allow_lan"], true);
    session.connect(None).await.expect("connect with LAN on");
    let view = session.snapshot_view(false);
    assert!(view.allow_lan);
    assert!(
        session
            .active_local_proxy_addr()
            .expect("system proxy addr")
            .ip()
            .is_unspecified()
    );
    for (key, port) in ports {
        let entry = view
            .local_inbounds
            .iter()
            .find(|entry| entry.key == key)
            .expect("local inbound view");
        assert_eq!(entry.listening_addr, format!("0.0.0.0:{port}"));
    }
    for (port, body) in expected {
        assert_proxy_ok(loopback(port), origin_port, body).await;
        assert_proxy_ok(lan(port), origin_port, body).await;
    }

    // 2a. Multiple clients can share one local inbound port concurrently.
    let mut clients = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let addr = lan(port_a);
        clients.spawn(async move { fetch_through(addr, origin_port).await });
    }
    while let Some(result) = clients.join_next().await {
        let body = result.expect("join").expect("concurrent fetch");
        assert!(
            body.ends_with("entry-a"),
            "concurrent fetch returned unexpected body: {body}"
        );
    }

    // 3. Turning the same switch off returns every listener to loopback-only.
    session.disconnect().await;
    let mixed_port = session.mixed_listen().port();
    session
        .apply_mixed_listen_config(mixed_port, false)
        .await
        .expect("disable LAN sharing");
    assert!(!session.allow_lan());
    session
        .connect(None)
        .await
        .expect("connect with LAN off again");
    let view = session.snapshot_view(false);
    assert!(!view.allow_lan);
    assert!(
        session
            .active_local_proxy_addr()
            .expect("system proxy addr")
            .ip()
            .is_loopback()
    );
    for (key, port) in ports {
        let entry = view
            .local_inbounds
            .iter()
            .find(|entry| entry.key == key)
            .expect("local inbound view");
        assert_eq!(entry.listening_addr, format!("127.0.0.1:{port}"));
    }
    for (port, body) in expected {
        assert_lan_blocked(lan(port)).await;
        assert_proxy_ok(loopback(port), origin_port, body).await;
    }

    session.disconnect().await;
    origin_a_task.abort();
    origin_b_task.abort();
    ss_a_task.abort();
    ss_b_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
