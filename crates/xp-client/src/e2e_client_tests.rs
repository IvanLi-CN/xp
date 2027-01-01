//! End-to-end tests covering System Proxy, UtunPacketIo TUN + DNS + SS2022, and shell prefs.

use crate::config::{ClientIngressMode, DnsEnhancedMode, Endpoint, ServerConfig, TransportConfig};
use crate::profile::ResourceProfile;
use crate::routing::RoutingMode;
use crate::session::ClientSession;
use crate::unix_packet_io::UtunPacketIo;
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use xp_proxy_core::ss2022::{
    ReplayCache, ServerConfig as SsServerConfig, ServerUser, SsAddress, accept_tcp, decode_psk_b64,
};

const SERVER_PSK_B64: &str = "AQEBAQEBAQEBAQEBAQEBAQ==";
const USER_PSK_B64: &str = "AgICAgICAgICAgICAgICAg==";
const TUN_AF_INET: [u8; 4] = [0, 0, 0, 2];
const FAKE_DNS_IP: [u8; 4] = [198, 51, 100, 53];
const FAKE_ORIGIN_IP: [u8; 4] = [198, 51, 100, 42];

fn scratch_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("xp-client-e2e-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn pick_free_loopback_port() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr")
}

fn dgram_pair() -> (OwnedFd, OwnedFd) {
    let mut fds = [0i32; 2];
    // Safety: creates a connected Unix datagram socket pair.
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
    assert_eq!(rc, 0, "socketpair failed: {}", io::Error::last_os_error());
    // Safety: kernel returned two fresh uniquely owned descriptors.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn ss_endpoint(addr: SocketAddr) -> Endpoint {
    Endpoint {
        id: "ep-ss-e2e".to_owned(),
        name: "Local-SS2022".to_owned(),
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
    direct_origin: Option<SocketAddr>,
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
                match session.target().clone() {
                    SsAddress::Ip(ip_addr)
                        if ip_addr.ip() == IpAddr::V4(Ipv4Addr::from(FAKE_DNS_IP))
                            && ip_addr.port() == 53 =>
                    {
                        let _ = serve_mock_dns_tcp(&mut session).await;
                    }
                    SsAddress::Ip(ip_addr)
                        if ip_addr.ip() == IpAddr::V4(Ipv4Addr::from(FAKE_ORIGIN_IP))
                            && ip_addr.port() == 8080 =>
                    {
                        let mut req = [0u8; 512];
                        let n = session.read(&mut req).await.unwrap_or(0);
                        if n > 0 {
                            let body = b"tun-ss2022-ok";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = session.write_all(resp.as_bytes()).await;
                            let _ = session.write_all(body).await;
                            let _ = session.shutdown().await;
                        }
                    }
                    SsAddress::Domain(host, _port) if host == "proxied.example" => {
                        if let Some(origin) = direct_origin
                            && let Ok(mut upstream) = TcpStream::connect(origin).await
                        {
                            let _ =
                                tokio::io::copy_bidirectional(&mut session, &mut upstream).await;
                        }
                    }
                    SsAddress::Domain(host, _port) if host.ends_with(".proxied.test") => {
                        let mut req = [0u8; 512];
                        let n = session.read(&mut req).await.unwrap_or(0);
                        if n > 0 {
                            let body = b"tun-ss2022-ok";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = session.write_all(resp.as_bytes()).await;
                            let _ = session.write_all(body).await;
                            let _ = session.shutdown().await;
                        }
                    }
                    _ => {}
                }
            });
        }
    });
    (addr, task)
}

async fn serve_mock_dns_tcp<S>(stream: &mut S) -> io::Result<()>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let qlen = usize::from(u16::from_be_bytes(len_buf));
    let mut query = vec![0u8; qlen];
    stream.read_exact(&mut query).await?;
    let qend = query_question_end(&query).ok_or_else(|| io::Error::other("bad dns query"))?;
    let mut resp = Vec::with_capacity(qend + 16);
    resp.extend_from_slice(&query[..2]);
    resp.extend_from_slice(&0x8180u16.to_be_bytes());
    resp.extend_from_slice(&1u16.to_be_bytes());
    resp.extend_from_slice(&1u16.to_be_bytes());
    resp.extend_from_slice(&0u16.to_be_bytes());
    resp.extend_from_slice(&0u16.to_be_bytes());
    resp.extend_from_slice(&query[12..qend]);
    resp.extend_from_slice(&[0xC0, 0x0C]);
    resp.extend_from_slice(&1u16.to_be_bytes()); // A
    resp.extend_from_slice(&1u16.to_be_bytes()); // IN
    resp.extend_from_slice(&60u32.to_be_bytes()); // TTL
    resp.extend_from_slice(&4u16.to_be_bytes());
    resp.extend_from_slice(&FAKE_ORIGIN_IP);
    let rlen = (resp.len() as u16).to_be_bytes();
    stream.write_all(&rlen).await?;
    stream.write_all(&resp).await?;
    stream.flush().await?;
    Ok(())
}

fn query_question_end(msg: &[u8]) -> Option<usize> {
    let mut pos = 12usize;
    while pos < msg.len() {
        let len = usize::from(msg[pos]);
        if len == 0 {
            return (pos + 5 <= msg.len()).then_some(pos + 5);
        }
        pos += 1 + len;
    }
    None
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

#[tokio::test]
async fn system_proxy_e2e_routes_ss2022_and_direct_with_metrics() {
    let dir = scratch_dir("sysproxy");
    let (origin_addr, origin_task) = spawn_echo_http_origin().await;
    let (ss_addr, ss_task) = spawn_ss2022_server(Some(origin_addr)).await;
    let mixed_listen = pick_free_loopback_port();

    let mut session =
        ClientSession::load_or_init(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    let cfg = session.config().clone();
    assert_eq!(
        cfg.dns.proxy_server_nameserver.first().map(String::as_str),
        Some("223.5.5.5:53")
    );
    assert_eq!(
        cfg.dns.direct_nameserver.first().map(String::as_str),
        Some("223.5.5.5:53")
    );

    session
        .update_ingress_prefs(|ingress| {
            ingress.mode = ClientIngressMode::SystemProxy;
            ingress.mixed_listen = mixed_listen;
        })
        .unwrap();
    let mut updated = session.config().clone();
    updated.endpoints = vec![ss_endpoint(ss_addr)];
    updated.selected = "ep-ss-e2e".to_owned();
    updated.routing.mode = RoutingMode::Rule;
    updated.routing.rules = vec![
        "DOMAIN-SUFFIX,proxied.example,PROXY".to_owned(),
        "IP-CIDR,127.0.0.1/32,DIRECT,no-resolve".to_owned(),
    ];
    crate::store::save(session.config_path(), &updated).unwrap();

    let mut session =
        ClientSession::load_or_init(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    session.connect(None).await.expect("connect system proxy");
    let proxy_addr = session.active_local_proxy_addr().expect("proxy addr");

    // 1. HTTP/1.1 CONNECT proxied.example:<origin_port> -> encrypted SS2022 -> origin.
    let mut http_client = TcpStream::connect(proxy_addr).await.expect("dial proxy");
    let req = format!(
        "CONNECT proxied.example:{} HTTP/1.1\r\nHost: proxied.example:{}\r\n\r\n",
        origin_addr.port(),
        origin_addr.port()
    );
    http_client.write_all(req.as_bytes()).await.unwrap();
    let mut hdr = [0u8; 64];
    let n = http_client.read(&mut hdr).await.unwrap();
    assert!(std::str::from_utf8(&hdr[..n]).unwrap().contains("200"));
    http_client
        .write_all(b"GET / HTTP/1.1\r\nHost: proxied.example\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut body = String::new();
    http_client.read_to_string(&mut body).await.unwrap();
    assert!(body.ends_with("origin-ok"), "unexpected body: {body}");

    // 2. SOCKS5 CONNECT 127.0.0.1:<origin_port> -> DIRECT -> origin.
    let mut socks = TcpStream::connect(proxy_addr).await.expect("dial socks");
    socks.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    socks.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, [0x05, 0x00]);
    let port_be = origin_addr.port().to_be_bytes();
    socks
        .write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_be[0], port_be[1]])
        .await
        .unwrap();
    let mut srep = [0u8; 10];
    socks.read_exact(&mut srep).await.unwrap();
    assert_eq!(srep[1], 0x00);
    socks
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut sbody = String::new();
    socks.read_to_string(&mut sbody).await.unwrap();
    assert!(sbody.ends_with("origin-ok"), "unexpected body: {sbody}");

    let view = session.snapshot_view(false);
    assert!(view.metrics.proxy_flows >= 1);
    assert!(view.metrics.direct_flows >= 1);
    assert!(view.metrics.bytes_from_lan > 0);
    assert!(view.metrics.bytes_to_lan > 0);

    session.disconnect().await;
    origin_task.abort();
    ss_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn persisted_shell_prefs_and_hard_profile_roundtrip() {
    let dir = scratch_dir("prefs");
    let cfg_path = dir.join("config.json");
    let mut session = ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).unwrap();
    session
        .update_ingress_prefs(|ingress| {
            ingress.theme_mode = "dark".to_owned();
            ingress.close_to_tray = false;
            ingress.hide_dock_icon = true;
            ingress.launch_at_login = true;
        })
        .unwrap();
    // Soft default limits exceed Hard ceilings -> switching must fail closed without mutation.
    assert!(
        session
            .set_resource_profile(ResourceProfile::Hard)
            .await
            .is_err()
    );
    assert_eq!(session.profile(), ResourceProfile::Soft);
    assert!(!session.ingress_config().low_memory_hard);

    let mut small = session.config().clone();
    small.limits.max_connections = 64;
    small.limits.tcp_buffer_kib = 8;
    small.dns.cache_max_size = 256;
    crate::store::save(&cfg_path, &small).unwrap();
    let mut session = ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).unwrap();
    session
        .set_resource_profile(ResourceProfile::Hard)
        .await
        .expect("switch to hard profile");

    // Cold reload honors persisted low_memory_hard even when default argument is Soft.
    let reloaded = ClientSession::load_or_init(cfg_path, ResourceProfile::Soft).unwrap();
    assert_eq!(reloaded.profile(), ResourceProfile::Hard);
    let view = reloaded.snapshot_view(false);
    assert_eq!(view.theme_mode, "dark");
    assert!(!view.close_to_tray);
    assert!(view.hide_dock_icon);
    assert!(view.launch_at_login);
    assert!(view.low_memory_hard);
    assert_eq!(view.bootstrap_dns, "223.5.5.5:53");
    assert_eq!(view.tunnel_dns, "223.5.5.5:53");
    let _ = std::fs::remove_dir_all(&dir);
}

struct VecDevice {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}

struct VecRx(Vec<u8>);
struct VecTx<'a>(&'a mut VecDeque<Vec<u8>>);

impl RxToken for VecRx {
    fn consume<R, F>(mut self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&mut self.0)
    }
}

impl TxToken for VecTx<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        self.0.push_back(buf);
        r
    }
}

impl Device for VecDevice {
    type RxToken<'a> = VecRx;
    type TxToken<'a> = VecTx<'a>;

    fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx.pop_front()?;
        Some((VecRx(pkt), VecTx(&mut self.tx)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VecTx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = 1420;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

fn set_nonblocking(fd: &OwnedFd) {
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0);
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(rc, 0);
}

fn build_dns_query(id: u16, name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 6]);
    for label in name.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&1u16.to_be_bytes()); // A
    out.extend_from_slice(&1u16.to_be_bytes()); // IN
    out
}

fn pump_utun_peer(peer_fd: &OwnedFd, dev: &mut VecDevice) {
    while let Some(pkt) = dev.tx.pop_front() {
        let mut frame = Vec::with_capacity(4 + pkt.len());
        frame.extend_from_slice(&TUN_AF_INET);
        frame.extend_from_slice(&pkt);
        let rc = unsafe { libc::write(peer_fd.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
        assert_eq!(rc as usize, frame.len());
    }
    let mut buf = [0u8; 2048];
    loop {
        let n = unsafe { libc::read(peer_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 4 {
            break;
        }
        assert_eq!(&buf[..4], &TUN_AF_INET);
        dev.rx.push_back(buf[4..n as usize].to_vec());
    }
}

#[tokio::test]
async fn tun_utun_fake_ip_prehandle_routes_via_ss2022() {
    let dir = scratch_dir("tun");
    let (ss_addr, ss_task) = spawn_ss2022_server(None).await;
    let session =
        ClientSession::load_or_init(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    let mut cfg = session.config().clone();
    cfg.dns.nameserver = vec!["198.51.100.53:53".to_owned()];
    cfg.dns.enhanced_mode = DnsEnhancedMode::FakeIp;
    cfg.dns.respect_rules = true;
    cfg.dns.proxy_server_nameserver = vec!["198.51.100.53:53".to_owned()];
    cfg.dns.direct_nameserver = vec!["198.51.100.53:53".to_owned()];
    cfg.endpoints = vec![ss_endpoint(ss_addr)];
    cfg.selected = "ep-ss-e2e".to_owned();
    cfg.routing.mode = RoutingMode::Rule;
    // MATCH,REJECT guarantees TCP only succeeds if fake-ip preHandle recovered the host.
    cfg.routing.rules = vec![
        "IP-CIDR,198.51.100.53/32,PROXY".to_owned(),
        "DOMAIN-SUFFIX,proxied.test,PROXY".to_owned(),
        "MATCH,REJECT".to_owned(),
    ];
    let mut ingress = cfg.ingress.unwrap_or_default();
    ingress.mode = ClientIngressMode::Tun;
    cfg.ingress = Some(ingress);
    crate::store::save(session.config_path(), &cfg).unwrap();

    let mut session =
        ClientSession::load_or_init(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    session.connect(None).await.expect("connect tun");
    let (utun_fd, peer_fd) = dgram_pair();
    set_nonblocking(&peer_fd);
    let utun_io = UtunPacketIo::new(utun_fd, 1420).expect("UtunPacketIo");
    session.attach_packet_io(utun_io).expect("attach packet io");

    // Client-side smoltcp stack acting as macOS host TUN 10.0.0.2/30 -> gateway 10.0.0.1.
    let mut dev = VecDevice {
        rx: VecDeque::new(),
        tx: VecDeque::new(),
    };
    let start = Instant::now();
    let mut iface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ip),
        &mut dev,
        SmolInstant::ZERO,
    );
    iface.update_ip_addrs(|addrs| {
        addrs
            .push(IpCidr::new(IpAddress::v4(10, 0, 0, 2), 30))
            .unwrap();
    });
    iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::new(10, 0, 0, 1))
        .unwrap();
    let mut sockets = SocketSet::new(vec![]);
    let udp_h = sockets.add(udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    ));
    let tcp_h = sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 4096]),
        tcp::SocketBuffer::new(vec![0; 4096]),
    ));

    // Phase 1: UDP DNS query from 10.0.0.2 -> 10.0.0.1:53.
    {
        let u = sockets.get_mut::<udp::Socket>(udp_h);
        u.bind(53000).unwrap();
        let query = build_dns_query(0x4242, "tun.proxied.test");
        u.send_slice(&query, IpEndpoint::new(IpAddress::v4(10, 0, 0, 1), 53))
            .unwrap();
    }
    let mut fake_target: Option<[u8; 4]> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && fake_target.is_none() {
        let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
        iface.poll(now, &mut dev, &mut sockets);
        pump_utun_peer(&peer_fd, &mut dev);
        let u = sockets.get_mut::<udp::Socket>(udp_h);
        if let Ok((data, _)) = u.recv()
            && data.len() >= 4
        {
            let ip = [
                data[data.len() - 4],
                data[data.len() - 3],
                data[data.len() - 2],
                data[data.len() - 1],
            ];
            if ip[0] == 198 && ip[1] == 18 {
                fake_target = Some(ip);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let fake_target = fake_target.expect("expected fake-ip DNS answer over utun");

    // Phase 2: TCP HTTP request from 10.0.0.2 -> fake IP:8080.
    {
        let t = sockets.get_mut::<tcp::Socket>(tcp_h);
        t.connect(
            iface.context(),
            IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::from_octets(fake_target)), 8080),
            40001,
        )
        .unwrap();
    }
    let mut sent = false;
    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
        iface.poll(now, &mut dev, &mut sockets);
        pump_utun_peer(&peer_fd, &mut dev);
        let t = sockets.get_mut::<tcp::Socket>(tcp_h);
        if !sent && t.can_send() {
            t.send_slice(b"GET / HTTP/1.1\r\nHost: tun.proxied.test\r\nConnection: close\r\n\r\n")
                .unwrap();
            sent = true;
        }
        if t.can_recv() {
            let mut tmp = [0u8; 512];
            if let Ok(n) = t.recv_slice(&mut tmp) {
                received.extend_from_slice(&tmp[..n]);
            }
        }
        if String::from_utf8_lossy(&received).contains("tun-ss2022-ok") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let resp_text = String::from_utf8_lossy(&received);
    assert!(
        resp_text.contains("tun-ss2022-ok"),
        "expected tun-ss2022-ok, got: {resp_text}"
    );
    let view = session.snapshot_view(false);
    assert_eq!(view.metrics.proxy_flows, 1);
    assert_eq!(view.metrics.rejected_flows, 0);
    assert!(view.metrics.dns_queries >= 1);

    session.disconnect().await;
    ss_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tun_netstack_routes_replies_to_lan_source_outside_tun_subnet() {
    let dir = scratch_dir("tun-lan-src");
    let (ss_addr, ss_task) = spawn_ss2022_server(None).await;
    let session =
        ClientSession::load_or_init(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    let mut cfg = session.config().clone();
    cfg.dns.nameserver = vec!["198.51.100.53:53".to_owned()];
    cfg.dns.enhanced_mode = DnsEnhancedMode::RedirHost;
    cfg.dns.respect_rules = true;
    cfg.dns.proxy_server_nameserver = vec!["198.51.100.53:53".to_owned()];
    cfg.dns.direct_nameserver = vec!["198.51.100.53:53".to_owned()];
    cfg.endpoints = vec![ss_endpoint(ss_addr)];
    cfg.selected = "ep-ss-e2e".to_owned();
    cfg.sniffer.enable = true;
    cfg.sniffer.sniff.http.ports = Some(vec![8081]);
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec![
        "IP-CIDR,198.51.100.53/32,PROXY".to_owned(),
        "DOMAIN-SUFFIX,proxied.test,PROXY".to_owned(),
        "MATCH,REJECT".to_owned(),
    ];
    let mut ingress = cfg.ingress.unwrap_or_default();
    ingress.mode = ClientIngressMode::Tun;
    cfg.ingress = Some(ingress);
    crate::store::save(session.config_path(), &cfg).unwrap();

    let mut session =
        ClientSession::load_or_init(dir.join("config.json"), ResourceProfile::Soft).unwrap();
    session.connect(None).await.expect("connect tun");
    let (utun_fd, peer_fd) = dgram_pair();
    set_nonblocking(&peer_fd);
    let utun_io = UtunPacketIo::new(utun_fd, 1420).expect("UtunPacketIo");
    session.attach_packet_io(utun_io).expect("attach packet io");

    // Client source 192.0.2.20/24 sits outside Netstack's 10.0.0.1/30 subnet.
    let mut dev = VecDevice {
        rx: VecDeque::new(),
        tx: VecDeque::new(),
    };
    let start = Instant::now();
    let mut iface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ip),
        &mut dev,
        SmolInstant::ZERO,
    );
    iface.update_ip_addrs(|addrs| {
        addrs
            .push(IpCidr::new(IpAddress::v4(192, 0, 2, 20), 24))
            .unwrap();
    });
    iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::new(10, 0, 0, 1))
        .unwrap();
    let mut sockets = SocketSet::new(vec![]);
    let udp_h = sockets.add(udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    ));
    let tcp_h = sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 4096]),
        tcp::SocketBuffer::new(vec![0; 4096]),
    ));

    // Phase 1: AnyIP UDP DNS query to 223.6.6.6:53 from 192.0.2.20.
    {
        let u = sockets.get_mut::<udp::Socket>(udp_h);
        u.bind(53001).unwrap();
        let query = build_dns_query(0x5353, "lan.proxied.test");
        u.send_slice(&query, IpEndpoint::new(IpAddress::v4(223, 6, 6, 6), 53))
            .unwrap();
    }
    let mut dns_ok = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !dns_ok {
        let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
        iface.poll(now, &mut dev, &mut sockets);
        pump_utun_peer(&peer_fd, &mut dev);
        let u = sockets.get_mut::<udp::Socket>(udp_h);
        if let Ok((data, _)) = u.recv()
            && data.len() >= 4
            && data[data.len() - 4..] == FAKE_ORIGIN_IP
        {
            dns_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(dns_ok, "expected AnyIP DNS reply to 192.0.2.20");

    // Phase 2: TCP HTTP request from 192.0.2.20 -> 198.51.100.42:8080.
    {
        let t = sockets.get_mut::<tcp::Socket>(tcp_h);
        t.connect(
            iface.context(),
            IpEndpoint::new(
                IpAddress::Ipv4(Ipv4Address::from_octets(FAKE_ORIGIN_IP)),
                8080,
            ),
            40002,
        )
        .unwrap();
    }
    let mut sent = false;
    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
        iface.poll(now, &mut dev, &mut sockets);
        pump_utun_peer(&peer_fd, &mut dev);
        let t = sockets.get_mut::<tcp::Socket>(tcp_h);
        if !sent && t.can_send() {
            t.send_slice(b"GET / HTTP/1.1\r\nHost: lan.proxied.test\r\nConnection: close\r\n\r\n")
                .unwrap();
            sent = true;
        }
        if t.can_recv() {
            let mut tmp = [0u8; 512];
            if let Ok(n) = t.recv_slice(&mut tmp) {
                received.extend_from_slice(&tmp[..n]);
            }
        }
        if String::from_utf8_lossy(&received).contains("tun-ss2022-ok") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let resp_text = String::from_utf8_lossy(&received);
    assert!(
        resp_text.contains("tun-ss2022-ok"),
        "expected tun-ss2022-ok for 192.0.2.20 source, got: {resp_text}"
    );

    // Phase 3: unmapped IP + HTTP Host must recover the domain through TUN sniffing.
    let tcp_h2 = sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 4096]),
        tcp::SocketBuffer::new(vec![0; 4096]),
    ));
    {
        let t = sockets.get_mut::<tcp::Socket>(tcp_h2);
        t.connect(
            iface.context(),
            IpEndpoint::new(
                IpAddress::Ipv4(Ipv4Address::from_octets([198, 51, 100, 43])),
                8081,
            ),
            40003,
        )
        .unwrap();
    }
    let mut sent = false;
    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
        iface.poll(now, &mut dev, &mut sockets);
        pump_utun_peer(&peer_fd, &mut dev);
        let t = sockets.get_mut::<tcp::Socket>(tcp_h2);
        if !sent && t.can_send() {
            t.send_slice(b"GET / HTTP/1.1\r\nHost: lan.proxied.test\r\nConnection: close\r\n\r\n")
                .unwrap();
            sent = true;
        }
        if t.can_recv() {
            let mut tmp = [0u8; 512];
            if let Ok(n) = t.recv_slice(&mut tmp) {
                received.extend_from_slice(&tmp[..n]);
            }
        }
        if String::from_utf8_lossy(&received).contains("tun-ss2022-ok") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        String::from_utf8_lossy(&received).contains("tun-ss2022-ok"),
        "expected sniffed Host to reach proxy: {}",
        String::from_utf8_lossy(&received)
    );

    session.disconnect().await;
    ss_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn snapshot_dialer_proxy_tunnels_two_ss2022_hops_end_to_end() {
    use crate::config::ClientConfig;
    use crate::ingress_config::ClientIngressConfig;
    use crate::routing::RoutingConfig;

    let hop_hits = Arc::new(AtomicUsize::new(0));
    let landing_hits = Arc::new(AtomicUsize::new(0));

    // Echo target server.
    let echo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    let echo_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = [0u8; 64];
            if let Ok(n) = sock.read(&mut buf).await {
                let _ = sock.write_all(&buf[..n]).await;
            }
        }
    });

    let spawn_ss = |hits: Arc<AtomicUsize>| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = Arc::new(SsServerConfig {
            server_psk: [1u8; 16],
            users: vec![ServerUser {
                user_id: "u1".into(),
                psk: [2u8; 16],
            }],
        });
        let replay = Arc::new(ReplayCache::new(64, Duration::from_secs(60)));
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                let cfg = Arc::clone(&cfg);
                let replay = Arc::clone(&replay);
                tokio::spawn(async move {
                    let Ok(mut session) = accept_tcp(sock, &cfg, &replay).await else {
                        return;
                    };
                    let target = match session.target().clone() {
                        SsAddress::Ip(sa) => sa,
                        SsAddress::Domain(h, p) => match tokio::net::lookup_host((h, p)).await {
                            Ok(mut it) => match it.next() {
                                Some(sa) => sa,
                                None => return,
                            },
                            Err(_) => return,
                        },
                    };
                    if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut session, &mut outbound).await;
                    }
                });
            }
        });
        (addr, task)
    };

    let (hop_addr, hop_task) = spawn_ss(Arc::clone(&hop_hits)).await;
    let (landing_addr, landing_task) = spawn_ss(Arc::clone(&landing_hits)).await;

    let mk_ep = |id: &str, addr: std::net::SocketAddr, dp: Option<&str>| Endpoint {
        id: id.into(),
        name: id.into(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address: addr.to_string(),
            dialer_proxy: dp.map(str::to_owned),
            transport: TransportConfig::Ss2022 {
                server_psk: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [1u8; 16],
                ),
                user_psk: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [2u8; 16],
                ),
            },
        },
    };
    let cfg = ClientConfig {
        schema_version: 1,
        wan_iface: None,
        tun: crate::config::TunConfig {
            name: "xp0".into(),
            mtu: 1420,
        },
        limits: crate::config::LimitsConfig {
            max_connections: 256,
            tcp_buffer_kib: 16,
        },
        dns: crate::config::DnsConfig {
            cache_max_size: 512,
            ..crate::config::DnsConfig::default()
        },
        sniffer: Default::default(),
        diagnostics: Default::default(),
        server: None,
        endpoints: vec![
            mk_ep("hop-ss", hop_addr, None),
            mk_ep("land-ss-chain", landing_addr, Some("Relay")),
        ],
        selected: "land-ss-chain".into(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: std::collections::BTreeMap::new(),
        ingress: Some(ClientIngressConfig::default()),
        routing: RoutingConfig {
            mode: RoutingMode::Rule,
            rules: vec!["MATCH,land-ss-chain".into()],
            proxy_groups: vec![crate::policy_groups::ProxyGroup {
                name: "Relay".into(),
                kind: crate::policy_groups::GroupType::UrlTest,
                proxies: vec!["hop-ss".into()],
                url: Some("https://www.gstatic.com/generate_204".into()),
                interval: Some(60),
                tolerance: Some(50),
                timeout: Some(4_000),
                default_selected: None,
                strategy: None,
                lazy: true,
                max_failed_times: None,
                hidden: true,
                disable_udp: false,
            }],
            ..Default::default()
        },
    };
    cfg.validate_with(ResourceProfile::Soft).expect("valid");
    let snapshot = crate::config::build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let weak_chain = Arc::downgrade(snapshot.pools.get("land-ss-chain").expect("chain pool"));
    let weak_hop = Arc::downgrade(snapshot.pools.get("hop-ss").expect("hop pool"));
    let chain_pool = snapshot.pools.get("land-ss-chain").expect("chain pool");
    let mut flow = chain_pool
        .connect(&xp_transport::Target::new("127.0.0.1", echo_addr.port()))
        .await
        .expect("two-hop connect");
    flow.write_all(b"two-hop-ok").await.expect("write");
    let mut reply = [0u8; 10];
    flow.read_exact(&mut reply).await.expect("read");
    assert_eq!(&reply, b"two-hop-ok");
    assert!(hop_hits.load(Ordering::SeqCst) >= 1, "must traverse hop");
    assert!(
        landing_hits.load(Ordering::SeqCst) >= 1,
        "must traverse landing"
    );
    drop(flow);
    drop(snapshot);
    assert!(
        weak_chain.upgrade().is_none() && weak_hop.upgrade().is_none(),
        "DialerRegistry must not hold strong Pool cycle after snapshot drop"
    );
    hop_task.abort();
    landing_task.abort();
    echo_task.abort();
}
