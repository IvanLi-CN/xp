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
