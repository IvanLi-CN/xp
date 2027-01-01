//! End-to-end coverage for the single global LAN sharing switch.
//!
//! Drives a real `ClientSession`, real system proxy and local inbound listeners, and a real
//! SS2022 upstream + HTTP origin. Proves that `allow_lan` controls both listener families
//! together, survives persistence, and actually admits LAN peers only while enabled.

use crate::config::{ClientIngressMode, Endpoint, ServerConfig, TransportConfig};
use crate::ingress_config::{ClientIngressConfig, LocalInboundConfig, LocalInboundTarget};
use crate::policy_groups::{GroupType, ProxyGroup};
use crate::profile::ResourceProfile;
use crate::routing::RoutingMode;
use crate::session::ClientSession;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xp_proxy_core::ss2022::{
    ReplayCache, ServerConfig as SsServerConfig, ServerUser, SsAddress, accept_tcp, decode_psk_b64,
};

const SERVER_PSK_B64: &str = "AQEBAQEBAQEBAQEBAQEBAQ==";
const USER_PSK_B64: &str = "AgICAgICAgICAgICAgICAg==";

fn scratch_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "xp-client-lan-e2e-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn pick_free_ports<const N: usize>() -> [u16; N] {
    let mut ports = Vec::with_capacity(N);
    // Stay below the OS ephemeral range so proxy dials in earlier phases cannot
    // grab a future listener port as their local source port.
    for port in 20000u16..30000 {
        let Ok(listener) = std::net::TcpListener::bind(("0.0.0.0", port)) else {
            continue;
        };
        if listener.local_addr().is_ok_and(|addr| addr.port() == port) {
            ports.push(port);
            if ports.len() == N {
                break;
            }
        }
    }
    assert_eq!(ports.len(), N, "not enough free ports in 20000..30000");
    ports.try_into().expect("exact port count")
}

fn is_private_lan(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_private()
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
}

fn local_lan_ipv4() -> Option<Ipv4Addr> {
    if let Ok(raw) = std::env::var("XP_E2E_LAN_IP")
        && let Ok(ip) = raw.parse::<Ipv4Addr>()
    {
        return Some(ip);
    }
    // Safety: `getifaddrs` returns a linked list valid until `freeifaddrs`.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut current = list;
        let mut chosen = None;
        while !current.is_null() {
            let ifa = &*current;
            if !ifa.ifa_addr.is_null() && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET {
                let sin = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                if !ip.is_loopback() && !ip.is_link_local() && is_private_lan(ip) {
                    chosen = Some(ip);
                    break;
                }
            }
            current = ifa.ifa_next;
        }
        libc::freeifaddrs(list);
        chosen
    }
}

fn landing_group(name: &str, proxies: &[&str]) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind: GroupType::Select,
        proxies: proxies.iter().map(|proxy| (*proxy).to_owned()).collect(),
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }
}

fn ss_endpoint(id: &str, name: &str, addr: SocketAddr) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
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

async fn spawn_ss2022_server(
    direct_origin: SocketAddr,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ss");
    let addr = listener.local_addr().expect("ss addr");
    let cfg = Arc::new(SsServerConfig {
        server_psk: decode_psk_b64(SERVER_PSK_B64).expect("server psk"),
        users: vec![ServerUser {
            user_id: "u-e2e".to_owned(),
            psk: decode_psk_b64(USER_PSK_B64).expect("user psk"),
        }],
    });
    let replay = Arc::new(ReplayCache::new(64, Duration::from_secs(60)));
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cfg = Arc::clone(&cfg);
            let replay = Arc::clone(&replay);
            tokio::spawn(async move {
                let Ok(mut session) = accept_tcp(stream, &cfg, &replay).await else {
                    return;
                };
                if let SsAddress::Domain(host, _) = session.target().clone()
                    && host == "proxied.example"
                    && let Ok(mut upstream) = TcpStream::connect(direct_origin).await
                {
                    let _ = tokio::io::copy_bidirectional(&mut session, &mut upstream).await;
                }
            });
        }
    });
    (addr, task)
}

async fn spawn_echo_http_origin() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n > 0 {
                    let body = b"origin-ok";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });
    (addr, task)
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

async fn assert_proxy_ok(addr: SocketAddr, origin_port: u16) {
    let body = fetch_through(addr, origin_port)
        .await
        .unwrap_or_else(|err| panic!("proxy fetch via {addr} failed: {err}"));
    assert!(
        body.ends_with("origin-ok"),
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
    let Some(lan_ip) = local_lan_ipv4() else {
        eprintln!("skipping LAN sharing E2E: no private LAN IPv4 address available");
        return;
    };
    println!("LAN sharing E2E using LAN peer address {lan_ip}");

    let dir = scratch_dir("global-lan");
    let (origin_addr, origin_task) = spawn_echo_http_origin().await;
    let (ss_addr, ss_task) = spawn_ss2022_server(origin_addr).await;
    let [sys_port, port_a, port_b, port_c] = pick_free_ports::<4>();
    let origin_port = origin_addr.port();

    let path = dir.join("config.json");
    let session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let mut cfg = session.config().clone();
    cfg.endpoints = vec![
        ss_endpoint("ep-e2e-a", "Local-A", ss_addr),
        ss_endpoint("ep-e2e-b", "Local-B", ss_addr),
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
    for port in [sys_port, port_a, port_b, port_c] {
        assert_proxy_ok(loopback(port), origin_port).await;
        assert_lan_blocked(lan(port)).await;
    }
    assert!(session.snapshot_view(false).metrics.proxy_flows >= 3);

    // 2. One switch turns both listener families into wildcard listeners and persists.
    session.disconnect().await;
    session
        .set_allow_lan(true)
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
    for port in [sys_port, port_a, port_b, port_c] {
        assert_proxy_ok(loopback(port), origin_port).await;
        assert_proxy_ok(lan(port), origin_port).await;
    }

    // 3. Turning the same switch off returns every listener to loopback-only.
    session.disconnect().await;
    session
        .set_allow_lan(false)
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
    for port in [sys_port, port_a, port_b, port_c] {
        assert_lan_blocked(lan(port)).await;
        assert_proxy_ok(loopback(port), origin_port).await;
    }

    session.disconnect().await;
    origin_task.abort();
    ss_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
