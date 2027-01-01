use super::*;
use crate::config::{ClientConfig, DnsConfig, LimitsConfig, TunConfig, build_routing_snapshot};
use crate::profile::ResourceProfile;
use crate::routing::{PolicyTarget, RoutingConfig, RoutingMode};
use std::sync::atomic::AtomicUsize;

fn direct_config(rules: Vec<String>, mode: RoutingMode) -> ClientConfig {
    ClientConfig {
        schema_version: 1,
        wan_iface: None,
        tun: TunConfig {
            name: "xp0".into(),
            mtu: 1420,
        },
        limits: LimitsConfig {
            max_connections: 256,
            tcp_buffer_kib: 8,
        },
        dns: DnsConfig {
            upstream: "1.1.1.1:53".into(),
            bootstrap_upstream: None,
            cache_entries: 128,
        },
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: std::collections::BTreeMap::new(),
        ingress: None,
        routing: RoutingConfig {
            mode,
            rules,
            ..Default::default()
        },
    }
}

async fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let addr = listener.local_addr().expect("echo addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let _ = stream.write_all(&buf[..n]).await;
                }
            });
        }
    });
    addr
}

async fn http_origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong")
                .await;
        }
    });
    addr
}

async fn start_proxy(cfg: &ClientConfig) -> (LocalProxyHandle, Arc<Metrics>) {
    let snapshot = build_routing_snapshot(cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 64));
    let metrics = Arc::new(Metrics::new());
    let handle = spawn(
        "127.0.0.1:0".parse().unwrap(),
        dispatcher,
        resolver,
        Arc::clone(&metrics),
    )
    .await
    .expect("spawn proxy");
    (handle, metrics)
}

fn proxy_context(
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
) -> LocalProxyContext {
    LocalProxyContext {
        dispatcher,
        resolver,
        metrics,
        vlan_cidrs: empty_vlan_priority_cidrs(),
        vlan_dialer: empty_vlan_dialer_slot(),
    }
}

#[tokio::test]
async fn rejects_non_loopback_listen_address() {
    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let error = spawn(
        "0.0.0.0:0".parse().unwrap(),
        Arc::new(Dispatcher::new(snapshot)),
        Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 64)),
        Arc::new(Metrics::new()),
    )
    .await
    .err()
    .expect("must reject non-loopback");
    assert!(error.to_string().contains("loopback"), "{error}");
}

#[test]
fn lan_sharing_peer_filter_rejects_public_addresses() {
    assert!(peer_allowed("127.0.0.1".parse().unwrap(), false));
    assert!(!peer_allowed("192.168.1.20".parse().unwrap(), false));
    assert!(peer_allowed("192.168.1.20".parse().unwrap(), true));
    assert!(peer_allowed("10.1.2.3".parse().unwrap(), true));
    assert!(peer_allowed("172.16.5.6".parse().unwrap(), true));
    assert!(peer_allowed("100.64.5.6".parse().unwrap(), true));
    assert!(peer_allowed("169.254.1.2".parse().unwrap(), true));
    assert!(!peer_allowed("8.8.8.8".parse().unwrap(), true));
    assert!(!peer_allowed("203.0.113.9".parse().unwrap(), true));
    assert!(peer_allowed("::1".parse().unwrap(), true));
    assert!(peer_allowed("fd00::1".parse().unwrap(), true));
    assert!(peer_allowed("fe80::1".parse().unwrap(), true));
    assert!(!peer_allowed("2001:4860:4860::8888".parse().unwrap(), true));
    assert!(!peer_allowed("::ffff:8.8.8.8".parse().unwrap(), true));
}

#[tokio::test]
async fn local_inbound_lan_binding_accepts_unspecified_and_rejects_loopback() {
    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 64));
    let metrics = Arc::new(Metrics::new());
    let error = spawn_local_inbound(
        "127.0.0.1:0".parse().unwrap(),
        true,
        PolicyTarget::Endpoint("ep".into()),
        proxy_context(
            Arc::clone(&dispatcher),
            Arc::clone(&resolver),
            Arc::clone(&metrics),
        ),
    )
    .await
    .err()
    .expect("LAN sharing requires unspecified bind");
    assert!(error.to_string().contains("unspecified"), "{error}");

    let handle = spawn_local_inbound(
        "0.0.0.0:0".parse().unwrap(),
        true,
        PolicyTarget::Endpoint("ep".into()),
        proxy_context(dispatcher, resolver, metrics),
    )
    .await
    .expect("LAN bind");
    assert!(handle.local_addr().ip().is_unspecified());
    handle.shutdown().await;
}

#[tokio::test]
async fn system_proxy_lan_binding_accepts_unspecified_and_rejects_loopback() {
    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 64));
    let metrics = Arc::new(Metrics::new());
    let error = spawn_system_proxy_with_vlan_dialer(
        "127.0.0.1:0".parse().unwrap(),
        true,
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Arc::clone(&metrics),
        empty_vlan_priority_cidrs(),
        empty_vlan_dialer_slot(),
    )
    .await
    .err()
    .expect("LAN sharing requires unspecified bind");
    assert!(error.to_string().contains("unspecified"), "{error}");

    let error = spawn_system_proxy_with_vlan_dialer(
        "0.0.0.0:0".parse().unwrap(),
        false,
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Arc::clone(&metrics),
        empty_vlan_priority_cidrs(),
        empty_vlan_dialer_slot(),
    )
    .await
    .err()
    .expect("loopback mode must reject unspecified bind");
    assert!(error.to_string().contains("loopback"), "{error}");

    let handle = spawn_system_proxy_with_vlan_dialer(
        "0.0.0.0:0".parse().unwrap(),
        true,
        dispatcher,
        resolver,
        metrics,
        empty_vlan_priority_cidrs(),
        empty_vlan_dialer_slot(),
    )
    .await
    .expect("LAN bind");
    assert!(handle.local_addr().ip().is_unspecified());
    handle.shutdown().await;
}

#[tokio::test]
async fn pinned_listener_fails_closed_instead_of_global_direct() {
    let echo = echo_server().await;
    let cfg = direct_config(vec!["MATCH,DIRECT".into()], RoutingMode::Direct);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let handle = spawn_local_inbound(
        "127.0.0.1:0".parse().unwrap(),
        false,
        PolicyTarget::Endpoint("missing".into()),
        proxy_context(
            Arc::new(Dispatcher::new(snapshot)),
            Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 64)),
            Arc::new(Metrics::new()),
        ),
    )
    .await
    .expect("spawn pinned listener");
    let mut client = TcpStream::connect(handle.local_addr()).await.unwrap();
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting = [0u8; 2];
    client.read_exact(&mut greeting).await.unwrap();
    assert_eq!(greeting, [0x05, 0x00]);
    let IpAddr::V4(ip) = echo.ip() else {
        panic!("ipv4");
    };
    let mut req = vec![0x05, 0x01, 0x00, 0x01];
    req.extend_from_slice(&ip.octets());
    req.extend_from_slice(&echo.port().to_be_bytes());
    client.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[1], 0x02, "pinned missing target must not fall back");
    handle.shutdown().await;
}

#[tokio::test]
async fn socks5_connect_and_udp_associate_and_metrics() {
    let echo = echo_server().await;
    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let (proxy, metrics) = start_proxy(&cfg).await;
    let addr = proxy.local_addr();

    // SOCKS5 CONNECT to IPv4 echo server.
    let mut client = TcpStream::connect(addr).await.expect("connect");
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting = [0u8; 2];
    client.read_exact(&mut greeting).await.unwrap();
    assert_eq!(greeting, [0x05, 0x00]);
    let IpAddr::V4(ip) = echo.ip() else {
        panic!("ipv4");
    };
    let mut req = vec![0x05, 0x01, 0x00, 0x01];
    req.extend_from_slice(&ip.octets());
    req.extend_from_slice(&echo.port().to_be_bytes());
    client.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[1], 0x00);
    client.write_all(b"hello").await.unwrap();
    let mut back = [0u8; 5];
    client.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hello");
    drop(client);

    // SOCKS5 UDP ASSOCIATE must be rejected with 0x07.
    let mut udp_req = TcpStream::connect(addr).await.expect("connect");
    udp_req.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    udp_req.read_exact(&mut greeting).await.unwrap();
    udp_req
        .write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .unwrap();
    udp_req.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[1], 0x07);
    drop(udp_req);

    tokio::time::sleep(Duration::from_millis(50)).await;
    let snap = metrics.snapshot();
    assert_eq!(snap.connections_total, 2);
    assert_eq!(snap.direct_flows, 1);
    assert_eq!(snap.bytes_from_lan, 5);
    assert_eq!(snap.bytes_to_lan, 5);
    assert_eq!(snap.connections_active, 0);
    proxy.shutdown().await;
}

#[tokio::test]
async fn http_connect_plain_http_and_reject_share_one_port() {
    let echo = echo_server().await;
    let origin = http_origin().await;
    let cfg = direct_config(
        vec![
            "DOMAIN,blocked.example,REJECT".into(),
            "MATCH,DIRECT".into(),
        ],
        RoutingMode::Rule,
    );
    let (proxy, metrics) = start_proxy(&cfg).await;
    let addr = proxy.local_addr();

    // HTTP CONNECT tunnel.
    let mut tunnel = TcpStream::connect(addr).await.unwrap();
    tunnel
        .write_all(format!("CONNECT {echo} HTTP/1.1\r\nHost: {echo}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = [0u8; 64];
    let n = tunnel.read(&mut buf).await.unwrap();
    assert!(std::str::from_utf8(&buf[..n]).unwrap().contains("200"));
    tunnel.write_all(b"ping").await.unwrap();
    let mut back = [0u8; 4];
    tunnel.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"ping");
    drop(tunnel);

    // Plain HTTP proxy request.
    let mut plain = TcpStream::connect(addr).await.unwrap();
    plain
        .write_all(
            format!(
                "GET http://{origin}/test HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut resp = Vec::new();
    plain.read_to_end(&mut resp).await.unwrap();
    assert!(String::from_utf8_lossy(&resp).ends_with("pong"));

    // Rejected domain rule returns 403 and increments rejected_flows.
    let mut rejected = TcpStream::connect(addr).await.unwrap();
    rejected
        .write_all(b"CONNECT blocked.example:443 HTTP/1.1\r\nHost: blocked.example:443\r\n\r\n")
        .await
        .unwrap();
    let mut rbuf = Vec::new();
    rejected.read_to_end(&mut rbuf).await.unwrap();
    assert!(String::from_utf8_lossy(&rbuf).contains("403"));

    tokio::time::sleep(Duration::from_millis(50)).await;
    let snap = metrics.snapshot();
    assert_eq!(snap.direct_flows, 2);
    assert_eq!(snap.rejected_flows, 1);
    assert!(snap.bytes_from_lan > 4);
    assert!(snap.bytes_to_lan > 4);
    proxy.shutdown().await;
}

#[tokio::test]
async fn direct_domain_target_connects_to_localhost() {
    let echo = echo_server().await;
    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let (proxy, _) = start_proxy(&cfg).await;
    let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
    client
        .write_all(
            format!(
                "CONNECT localhost:{} HTTP/1.1\r\nHost: localhost:{}\r\n\r\n",
                echo.port(),
                echo.port()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut header = [0u8; 64];
    let n = client.read(&mut header).await.unwrap();
    assert!(std::str::from_utf8(&header[..n]).unwrap().contains("200"));
    client.write_all(b"ok").await.unwrap();
    let mut back = [0u8; 2];
    client.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"ok");
    proxy.shutdown().await;
}

#[tokio::test]
async fn lazy_no_resolve_honors_domain_first_and_flag() {
    let domain_first = direct_config(
        vec![
            "DOMAIN-SUFFIX,example.com,REJECT".into(),
            "IP-CIDR,198.51.100.0/24,DIRECT".into(),
        ],
        RoutingMode::Rule,
    )
    .compile_routing_with(64)
    .expect("compile");
    let lookups = AtomicUsize::new(0);
    let (target, dest) = domain_first
        .decide_async(
            RoutingMode::Rule,
            FlowContext {
                dest: None,
                port: 443,
                domain: Some("www.example.com"),
                src: None,
                src_port: None,
                network: "tcp",
                inbound: "SOCKS5",
                process: None,
            },
            |_host| {
                lookups.fetch_add(1, Ordering::SeqCst);
                async { Some("198.51.100.42".parse().unwrap()) }
            },
        )
        .await;
    assert_eq!(target, PolicyTarget::Reject);
    assert_eq!(dest, None);
    assert_eq!(lookups.load(Ordering::SeqCst), 0);

    // `no-resolve` skips resolution when dest is missing.
    let no_resolve = direct_config(
        vec![
            "IP-CIDR,198.51.100.0/24,DIRECT,no-resolve".into(),
            "MATCH,REJECT".into(),
        ],
        RoutingMode::Rule,
    )
    .compile_routing_with(64)
    .expect("compile");
    let (target, _) = no_resolve
        .decide_async(
            RoutingMode::Rule,
            FlowContext {
                dest: None,
                port: 443,
                domain: Some("other.example"),
                src: None,
                src_port: None,
                network: "tcp",
                inbound: "SOCKS5",
                process: None,
            },
            |_host| {
                lookups.fetch_add(1, Ordering::SeqCst);
                async { Some("198.51.100.42".parse().unwrap()) }
            },
        )
        .await;
    assert_eq!(target, PolicyTarget::Reject);
    assert_eq!(lookups.load(Ordering::SeqCst), 0);

    // Missing `no-resolve` triggers exactly one lazy controlled lookup and matches.
    let resolving = direct_config(
        vec![
            "IP-CIDR,198.51.100.0/24,DIRECT".into(),
            "MATCH,REJECT".into(),
        ],
        RoutingMode::Rule,
    )
    .compile_routing_with(64)
    .expect("compile");
    let (target, dest) = resolving
        .decide_async(
            RoutingMode::Rule,
            FlowContext {
                dest: None,
                port: 443,
                domain: Some("other.example"),
                src: None,
                src_port: None,
                network: "tcp",
                inbound: "SOCKS5",
                process: None,
            },
            |_host| {
                lookups.fetch_add(1, Ordering::SeqCst);
                async { Some("198.51.100.42".parse().unwrap()) }
            },
        )
        .await;
    assert_eq!(target, PolicyTarget::Direct);
    assert_eq!(dest, Some("198.51.100.42".parse().unwrap()));
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
}

#[derive(Debug)]
struct NoopProtector;

impl xp_transport::SocketProtector for NoopProtector {
    #[cfg(unix)]
    fn protect_fd(&self, _fd: std::os::fd::RawFd, _is_ipv6: bool) -> io::Result<()> {
        Ok(())
    }
}

async fn spawn_mock_a_dns(ip: std::net::Ipv4Addr) -> SocketAddr {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind mock dns");
    let addr = sock.local_addr().expect("mock dns addr");
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
            if n < 12 {
                continue;
            }
            let mut pos = 12usize;
            while pos < n && buf[pos] != 0 {
                pos += 1 + usize::from(buf[pos]);
            }
            if pos + 5 > n {
                continue;
            }
            let qtype = u16::from_be_bytes([buf[pos + 1], buf[pos + 2]]);
            let qend = pos + 5;
            let mut resp = Vec::with_capacity(qend + 16);
            resp.extend_from_slice(&buf[..2]);
            resp.extend_from_slice(&0x8180u16.to_be_bytes());
            resp.extend_from_slice(&1u16.to_be_bytes());
            resp.extend_from_slice(&(if qtype == 1 { 1u16 } else { 0u16 }).to_be_bytes());
            resp.extend_from_slice(&0u16.to_be_bytes());
            resp.extend_from_slice(&0u16.to_be_bytes());
            resp.extend_from_slice(&buf[12..qend]);
            if qtype == 1 {
                resp.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                resp.extend_from_slice(&ip.octets());
            }
            let _ = sock.send_to(&resp, peer).await;
        }
    });
    addr
}

#[tokio::test]
async fn direct_domain_dial_prefers_bootstrap_dns_over_tunnel_fallback_ip() {
    let echo = echo_server().await;
    let mock_dns = spawn_mock_a_dns(std::net::Ipv4Addr::LOCALHOST).await;
    let protector = NoopProtector;
    // Unreachable TEST-NET-2 IP simulates an overseas GeoDNS result from the tunnel resolver.
    let blackhole: IpAddr = "198.51.100.1".parse().unwrap();
    let mut flow = crate::dispatch::direct_connect_with_fallback(
        &Target::new("cn.example", echo.port()),
        Some(blackhole),
        Some(&protector),
        mock_dns,
    )
    .await
    .expect("must connect via bootstrap DNS loopback instead of blackhole");
    flow.write_all(b"cn-ok").await.unwrap();
    let mut out = [0u8; 5];
    flow.read_exact(&mut out).await.unwrap();
    assert_eq!(&out, b"cn-ok");
}

#[tokio::test]
async fn shutdown_aborts_active_client_handlers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let hold_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let _ = accepted_tx.send(());
        std::future::pending::<()>().await;
        drop(sock);
    });

    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let (proxy, metrics) = start_proxy(&cfg).await;
    let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
    client
        .write_all(
            format!("CONNECT {upstream_addr} HTTP/1.1\r\nHost: {upstream_addr}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut hdr = [0u8; 64];
    let n = client.read(&mut hdr).await.unwrap();
    assert!(std::str::from_utf8(&hdr[..n]).unwrap().contains("200"));
    accepted_rx.await.unwrap();
    assert_eq!(metrics.snapshot().connections_active, 1);

    tokio::time::timeout(Duration::from_secs(2), proxy.shutdown())
        .await
        .expect("shutdown must abort active handlers promptly");
    assert_eq!(metrics.snapshot().connections_active, 0);
    hold_task.abort();
}

#[tokio::test]
async fn relay_error_cancels_idle_sibling_direction() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let rst_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let std_sock = sock.into_std().unwrap();
        let s2 = socket2::Socket::from(std_sock);
        let _ = s2.set_linger(Some(Duration::ZERO));
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(s2);
    });

    let cfg = direct_config(Vec::new(), RoutingMode::Direct);
    let (proxy, metrics) = start_proxy(&cfg).await;
    let _client = TcpStream::connect(proxy.local_addr()).await.unwrap();
    let mut client = _client;
    client
        .write_all(
            format!("CONNECT {upstream_addr} HTTP/1.1\r\nHost: {upstream_addr}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut hdr = [0u8; 64];
    let n = client.read(&mut hdr).await.unwrap();
    assert!(std::str::from_utf8(&hdr[..n]).unwrap().contains("200"));
    rst_task.await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while metrics.snapshot().connections_active != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(metrics.snapshot().connections_active, 0);
    proxy.shutdown().await;
}

#[derive(Debug, Default)]
struct RejectingProtector {
    calls: AtomicUsize,
}

impl xp_transport::SocketProtector for RejectingProtector {
    #[cfg(unix)]
    fn protect_fd(&self, _fd: std::os::fd::RawFd, _is_ipv6: bool) -> io::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "protector must not be invoked for VLAN bypass",
        ))
    }
}

fn dummy_ss_endpoint(id: &str) -> crate::config::Endpoint {
    crate::config::Endpoint {
        id: id.to_owned(),
        name: id.to_owned(),
        node_id: Some("node-test".to_owned()),
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: "198.51.100.10:8388".to_owned(),
            transport: crate::config::TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
            },
        },
    }
}

async fn start_proxy_with_vlan_and_dns(
    cfg: &ClientConfig,
    protector: Option<Arc<dyn xp_transport::SocketProtector>>,
    dns_upstream: SocketAddr,
    vlan_cidrs: Vec<IpNet>,
) -> (LocalProxyHandle, Arc<Resolver>, Arc<Metrics>) {
    let mut snapshot = build_routing_snapshot(cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    snapshot.protector = protector;
    snapshot.dns_upstream = dns_upstream;
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::new(dns_upstream, 64));
    let metrics = Arc::new(Metrics::new());
    let handle = spawn_with_vlan_cidrs(
        "127.0.0.1:0".parse().unwrap(),
        dispatcher,
        Arc::clone(&resolver),
        Arc::clone(&metrics),
        Arc::new(ArcSwap::from_pointee(vlan_cidrs)),
    )
    .await
    .expect("spawn proxy");
    (handle, resolver, metrics)
}

async fn spawn_counting_tcp_a_dns(ip: std::net::Ipv4Addr) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind counting tcp dns");
    let addr = listener.local_addr().expect("counting tcp dns addr");
    let queries = Arc::new(AtomicUsize::new(0));
    let q_bg = Arc::clone(&queries);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let q = Arc::clone(&q_bg);
            tokio::spawn(async move {
                let mut len_buf = [0u8; 2];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    return;
                }
                let qlen = usize::from(u16::from_be_bytes(len_buf));
                let mut buf = vec![0u8; qlen];
                if stream.read_exact(&mut buf).await.is_err() {
                    return;
                }
                q.fetch_add(1, Ordering::SeqCst);
                if buf.len() < 12 {
                    return;
                }
                let mut pos = 12usize;
                while pos < buf.len() && buf[pos] != 0 {
                    pos += 1 + usize::from(buf[pos]);
                }
                if pos + 5 > buf.len() {
                    return;
                }
                let qtype = u16::from_be_bytes([buf[pos + 1], buf[pos + 2]]);
                let qend = pos + 5;
                let mut resp = Vec::with_capacity(qend + 16);
                resp.extend_from_slice(&buf[..2]);
                resp.extend_from_slice(&0x8180u16.to_be_bytes());
                resp.extend_from_slice(&1u16.to_be_bytes());
                resp.extend_from_slice(&(if qtype == 1 { 1u16 } else { 0u16 }).to_be_bytes());
                resp.extend_from_slice(&0u16.to_be_bytes());
                resp.extend_from_slice(&0u16.to_be_bytes());
                resp.extend_from_slice(&buf[12..qend]);
                if qtype == 1 {
                    resp.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                    resp.extend_from_slice(&ip.octets());
                }
                let frame_len = (resp.len() as u16).to_be_bytes();
                let _ = stream.write_all(&frame_len).await;
                let _ = stream.write_all(&resp).await;
            });
        }
    });
    (addr, queries)
}

#[tokio::test]
async fn vlan_literal_ip_bypasses_global_and_reject_without_protector_or_dns() {
    let echo = echo_server().await;
    let protector = Arc::new(RejectingProtector::default());
    let (dns_addr, dns_queries) = spawn_counting_tcp_a_dns(std::net::Ipv4Addr::LOCALHOST).await;

    // RoutingMode::Global with an endpoint must still bypass directly without protector or DNS.
    let mut cfg_global = direct_config(Vec::new(), RoutingMode::Global);
    cfg_global.endpoints = vec![dummy_ss_endpoint("ep-1")];
    cfg_global.selected = "ep-1".into();
    let (proxy_global, _, metrics_global) = start_proxy_with_vlan_and_dns(
        &cfg_global,
        Some(protector.clone()),
        dns_addr,
        vec!["127.0.0.1/32".parse().unwrap()],
    )
    .await;
    let mut client = TcpStream::connect(proxy_global.local_addr()).await.unwrap();
    client
        .write_all(format!("CONNECT {echo} HTTP/1.1\r\nHost: {echo}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut hdr = [0u8; 64];
    let n = client.read(&mut hdr).await.unwrap();
    assert!(std::str::from_utf8(&hdr[..n]).unwrap().contains("200"));
    client.write_all(b"vlan").await.unwrap();
    let mut back = [0u8; 4];
    client.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"vlan");
    assert_eq!(metrics_global.snapshot().direct_flows, 1);
    assert_eq!(protector.calls.load(Ordering::SeqCst), 0);
    assert_eq!(dns_queries.load(Ordering::SeqCst), 0);
    proxy_global.shutdown().await;

    // Rule-mode REJECT must also be overridden for matching literal IPs (including v4-mapped v6).
    let cfg_reject = direct_config(vec!["MATCH,REJECT".into()], RoutingMode::Rule);
    let (proxy_reject, _, metrics_reject) = start_proxy_with_vlan_and_dns(
        &cfg_reject,
        Some(protector.clone()),
        dns_addr,
        vec!["127.0.0.1/32".parse().unwrap()],
    )
    .await;
    let mut socks = TcpStream::connect(proxy_reject.local_addr()).await.unwrap();
    socks.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting = [0u8; 2];
    socks.read_exact(&mut greeting).await.unwrap();
    let mut req = vec![0x05, 0x01, 0x00, 0x04];
    req.extend_from_slice(&std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets());
    req.extend_from_slice(&echo.port().to_be_bytes());
    socks.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    socks.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[1], 0x00);
    assert_eq!(metrics_reject.snapshot().direct_flows, 1);
    assert_eq!(metrics_reject.snapshot().rejected_flows, 0);
    assert_eq!(protector.calls.load(Ordering::SeqCst), 0);
    assert_eq!(dns_queries.load(Ordering::SeqCst), 0);
    proxy_reject.shutdown().await;
}

#[tokio::test]
async fn vlan_global_mode_domain_performs_zero_dns_queries() {
    let protector = Arc::new(RejectingProtector::default());
    let (dns_addr, dns_queries) = spawn_counting_tcp_a_dns(std::net::Ipv4Addr::LOCALHOST).await;
    let mut cfg = direct_config(Vec::new(), RoutingMode::Global);
    cfg.endpoints = vec![dummy_ss_endpoint("ep-1")];
    cfg.selected = "ep-1".into();
    let (proxy, _, metrics) = start_proxy_with_vlan_and_dns(
        &cfg,
        Some(protector.clone()),
        dns_addr,
        vec!["127.0.0.1/32".parse().unwrap()],
    )
    .await;
    let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
    client
        .write_all(b"CONNECT nas.home.invalid:443 HTTP/1.1\r\nHost: nas.home.invalid:443\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut resp)).await;
    let snap = metrics.snapshot();
    // Global mode routed the domain to the proxy endpoint (not VLAN direct bypass) with zero DNS.
    assert_eq!(snap.proxy_flows, 1);
    assert_eq!(snap.direct_flows, 0);
    assert_eq!(dns_queries.load(Ordering::SeqCst), 0);
    proxy.shutdown().await;
}

#[tokio::test]
async fn vlan_rule_mode_resolved_ip_overrides_reject_and_proxy_without_protector() {
    let echo = echo_server().await;
    let protector = Arc::new(RejectingProtector::default());
    let (dns_addr, dns_queries) = spawn_counting_tcp_a_dns(std::net::Ipv4Addr::LOCALHOST).await;

    // MATCH,REJECT exercises live controlled TCP DNS resolution via `connect_dns` (Direct).
    let cfg_reject = direct_config(
        vec![
            "IP-CIDR,198.51.100.0/24,REJECT".into(),
            "MATCH,REJECT".into(),
        ],
        RoutingMode::Rule,
    );
    let mut snap_reject = build_routing_snapshot(&cfg_reject, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    snap_reject.protector = Some(protector.clone());
    snap_reject.dns_upstream = dns_addr;
    // In `Rule` mode with no endpoints, `connect_dns` dials `dns_upstream` directly via
    // `snapshot.protector`; use a recording-only protector here so DNS succeeds while VLAN bypass
    // itself is still verified separately with `RejectingProtector` below.
    let dns_protector = Arc::new(NoopProtector);
    snap_reject.protector = Some(dns_protector);
    let disp_reject = Arc::new(Dispatcher::new(snap_reject));
    let res_reject = Arc::new(Resolver::new(dns_addr, 64));
    let met_reject = Arc::new(Metrics::new());
    let proxy_reject = spawn_with_vlan_cidrs(
        "127.0.0.1:0".parse().unwrap(),
        disp_reject,
        res_reject,
        Arc::clone(&met_reject),
        Arc::new(ArcSwap::from_pointee(vec!["127.0.0.1/32".parse().unwrap()])),
    )
    .await
    .expect("spawn proxy");
    let mut client = TcpStream::connect(proxy_reject.local_addr()).await.unwrap();
    let host = format!("nas.vlan.invalid:{}", echo.port());
    client
        .write_all(format!("CONNECT {host} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut hdr = [0u8; 64];
    let n = client.read(&mut hdr).await.unwrap();
    assert!(
        std::str::from_utf8(&hdr[..n]).unwrap().contains("200"),
        "fallback=MATCH,REJECT resp={}",
        String::from_utf8_lossy(&hdr[..n])
    );
    client.write_all(b"hi").await.unwrap();
    let mut back = [0u8; 2];
    client.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hi");
    assert_eq!(met_reject.snapshot().direct_flows, 1);
    assert_eq!(met_reject.snapshot().proxy_flows, 0);
    assert_eq!(met_reject.snapshot().rejected_flows, 0);
    assert!(dns_queries.load(Ordering::SeqCst) >= 1);
    proxy_reject.shutdown().await;

    // MATCH,PROXY with seeded Resolver answer proves RejectingProtector is never invoked and
    // host `lookup_host` is never called for `.invalid`.
    let mut cfg_proxy = direct_config(
        vec![
            "IP-CIDR,198.51.100.0/24,REJECT".into(),
            "MATCH,PROXY".into(),
        ],
        RoutingMode::Rule,
    );
    cfg_proxy.endpoints = vec![dummy_ss_endpoint("ep-1")];
    cfg_proxy.selected = "ep-1".into();
    let (proxy, resolver, metrics) = start_proxy_with_vlan_and_dns(
        &cfg_proxy,
        Some(protector.clone()),
        dns_addr,
        vec!["127.0.0.1/32".parse().unwrap()],
    )
    .await;
    resolver.seed_test_record(
        "nas.vlan.invalid",
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    );
    let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
    let host = format!("nas.vlan.invalid:{}", echo.port());
    client
        .write_all(format!("CONNECT {host} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut hdr = [0u8; 64];
    let n = client.read(&mut hdr).await.unwrap();
    assert!(
        std::str::from_utf8(&hdr[..n]).unwrap().contains("200"),
        "fallback=MATCH,PROXY resp={}",
        String::from_utf8_lossy(&hdr[..n])
    );
    client.write_all(b"ok").await.unwrap();
    let mut back = [0u8; 2];
    client.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"ok");
    assert_eq!(metrics.snapshot().direct_flows, 1);
    assert_eq!(metrics.snapshot().proxy_flows, 0);
    assert_eq!(metrics.snapshot().rejected_flows, 0);
    assert_eq!(protector.calls.load(Ordering::SeqCst), 0);
    proxy.shutdown().await;
}
