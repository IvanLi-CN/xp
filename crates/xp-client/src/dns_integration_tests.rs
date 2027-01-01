//! DNS resolver-role, fallback-filter, enhanced-mode, and local-proxy sniff integration tests.

use crate::config::{
    ClientConfig, DiagnosticsConfig, DnsConfig, DnsEnhancedMode, FakeIpFilterMode, FallbackFilter,
    LimitsConfig, SnifferConfig, SnifferProtocol, SnifferProtocols, TunConfig,
};
use crate::dispatch::Dispatcher;
use crate::dns::{Resolver, UDP_LIMIT};
use crate::dns_codec::{
    TYPE_A, TYPE_AAAA, build_error, build_query, build_response, parse_answers, parse_query,
};
use crate::local_proxy;
use crate::metrics::Metrics;
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinHandle;

#[derive(Debug)]
struct NoopProtector;

impl xp_transport::SocketProtector for NoopProtector {
    #[cfg(unix)]
    fn protect_fd(&self, _fd: std::os::fd::RawFd, _is_ipv6: bool) -> std::io::Result<()> {
        Ok(())
    }
}

enum MockReply {
    Addresses(Vec<IpAddr>, u32),
    Rcode(u8),
}

struct MockDns {
    addr: SocketAddr,
    queries: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for MockDns {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_dns<F>(handler: F) -> MockDns
where
    F: Fn(&str, u16) -> Option<MockReply> + Send + Sync + 'static,
{
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind mock dns");
    let addr = socket.local_addr().expect("mock dns addr");
    let queries = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&queries);
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((size, peer)) = socket.recv_from(&mut buf).await {
            counter.fetch_add(1, Ordering::SeqCst);
            let request = &buf[..size];
            let Some(parsed) = parse_query(request) else {
                continue;
            };
            let Some(reply) = handler(&parsed.name, parsed.qtype) else {
                continue;
            };
            let response = match reply {
                MockReply::Addresses(addresses, ttl) => {
                    build_response(request, &parsed, &addresses, ttl, UDP_LIMIT)
                }
                MockReply::Rcode(rcode) => build_error(request, &parsed, rcode),
            };
            let _ = socket.send_to(&response, peer).await;
        }
    });
    MockDns {
        addr,
        queries,
        task,
    }
}

fn answer_ip(ip: &str) -> MockReply {
    MockReply::Addresses(vec![ip.parse().expect("ip")], 60)
}

fn answer_server(ip: &'static str) -> impl Fn(&str, u16) -> Option<MockReply> {
    move |_name, qtype| {
        if qtype == TYPE_AAAA {
            Some(MockReply::Addresses(Vec::new(), 60))
        } else {
            Some(answer_ip(ip))
        }
    }
}

fn config_with(dns: DnsConfig, sniffer: SnifferConfig, rules: Vec<String>) -> ClientConfig {
    ClientConfig {
        schema_version: 1,
        wan_iface: None,
        tun: TunConfig {
            name: "xp0".into(),
            mtu: 1420,
        },
        limits: LimitsConfig {
            max_connections: 64,
            tcp_buffer_kib: 8,
        },
        dns,
        sniffer,
        diagnostics: DiagnosticsConfig::default(),
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: BTreeMap::new(),
        ingress: None,
        routing: RoutingConfig {
            mode: RoutingMode::Rule,
            rules,
            ..Default::default()
        },
    }
}

async fn dispatcher_for(config: &ClientConfig) -> Arc<Dispatcher> {
    let snapshot = crate::config::build_routing_snapshot(config, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    Arc::new(Dispatcher::new(snapshot))
}

fn resolver_for(dns: &DnsConfig, geoip: &BTreeMap<String, Vec<String>>) -> Resolver {
    Resolver::with_config(
        dns,
        geoip,
        &SnifferConfig::default(),
        &DiagnosticsConfig::default(),
        ResourceProfile::Soft,
    )
}

fn a_query(name: &str) -> Vec<u8> {
    build_query(0x2222, name, TYPE_A).expect("query")
}

fn first_ip(response: &[u8], qtype: u16) -> Option<IpAddr> {
    parse_answers(response, qtype).and_then(|(addresses, _)| addresses.first().copied())
}

#[tokio::test]
async fn default_resolver_applies_geoip_ipcidr_domain_and_policy_filters() {
    let main = spawn_dns(|name, qtype| {
        if qtype == TYPE_AAAA {
            return Some(MockReply::Addresses(Vec::new(), 60));
        }
        match name {
            "cn.example" => Some(answer_ip("198.51.100.5")),
            "foreign.example" => Some(answer_ip("203.0.113.5")),
            "private.example" => Some(answer_ip("10.1.2.3")),
            _ => Some(answer_ip("198.51.100.5")),
        }
    })
    .await;
    let fallback = spawn_dns(answer_server("203.0.113.9")).await;
    let policy = spawn_dns(answer_server("203.0.113.30")).await;
    let dispatcher = dispatcher_for(&config_with(
        DnsConfig::default(),
        SnifferConfig::default(),
        Vec::new(),
    ))
    .await;
    let geoip = BTreeMap::from([("cn".to_owned(), vec!["198.51.100.0/24".to_owned()])]);

    let mut dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", main.addr.port())],
        fallback: vec![format!("127.0.0.1:{}", fallback.addr.port())],
        fallback_filter: FallbackFilter {
            geoip: true,
            geoip_code: "cn".into(),
            ipcidr: Vec::new(),
            domain: Vec::new(),
        },
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &geoip);
    let cn = resolver
        .answer(&a_query("cn.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("cn");
    assert_eq!(first_ip(&cn, TYPE_A), Some("198.51.100.5".parse().unwrap()));
    let foreign = resolver
        .answer(&a_query("foreign.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("foreign");
    assert_eq!(
        first_ip(&foreign, TYPE_A),
        Some("203.0.113.9".parse().unwrap())
    );
    let private = resolver
        .answer(&a_query("private.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("private");
    assert_eq!(
        first_ip(&private, TYPE_A),
        Some("10.1.2.3".parse().unwrap())
    );

    // ipcidr has no private/CN exemption.
    dns.fallback_filter = FallbackFilter {
        geoip: false,
        geoip_code: "cn".into(),
        ipcidr: vec!["198.51.100.0/24".into()],
        domain: Vec::new(),
    };
    let resolver = resolver_for(&dns, &geoip);
    let rejected = resolver
        .answer(&a_query("cn.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("ipcidr");
    assert_eq!(
        first_ip(&rejected, TYPE_A),
        Some("203.0.113.9".parse().unwrap())
    );

    // fallback-filter.domain bypasses the main server.
    let main_before = main.queries.load(Ordering::SeqCst);
    dns.fallback_filter = FallbackFilter {
        geoip: false,
        geoip_code: "cn".into(),
        ipcidr: Vec::new(),
        domain: vec!["+.blocked.example".into()],
    };
    let resolver = resolver_for(&dns, &geoip);
    let blocked = resolver
        .answer(&a_query("a.blocked.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("blocked");
    assert_eq!(
        first_ip(&blocked, TYPE_A),
        Some("203.0.113.9".parse().unwrap())
    );
    assert_eq!(main.queries.load(Ordering::SeqCst), main_before);

    // nameserver-policy bypasses both main and fallback.
    let main_before = main.queries.load(Ordering::SeqCst);
    dns.fallback_filter = FallbackFilter::default();
    dns.nameserver_policy = BTreeMap::from([(
        "+.corp.example".to_owned(),
        vec![format!("127.0.0.1:{}", policy.addr.port())],
    )]);
    let resolver = resolver_for(&dns, &geoip);
    let corp = resolver
        .answer(&a_query("a.corp.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("policy");
    assert_eq!(
        first_ip(&corp, TYPE_A),
        Some("203.0.113.30".parse().unwrap())
    );
    assert_eq!(main.queries.load(Ordering::SeqCst), main_before);

    // lazy fallback still produces the fallback answer.
    dns.nameserver_policy.clear();
    dns.fallback_lazy_query = true;
    dns.fallback_filter = FallbackFilter {
        geoip: true,
        geoip_code: "cn".into(),
        ipcidr: Vec::new(),
        domain: Vec::new(),
    };
    let resolver = resolver_for(&dns, &geoip);
    let lazy = resolver
        .answer(&a_query("foreign.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("lazy");
    assert_eq!(
        first_ip(&lazy, TYPE_A),
        Some("203.0.113.9".parse().unwrap())
    );
}

#[tokio::test]
async fn multi_server_race_servfail_and_non_ip_forwarding() {
    let silent = spawn_dns(|_name, _qtype| None).await;
    let fast = spawn_dns(answer_server("198.51.100.44")).await;
    let fallback = spawn_dns(answer_server("203.0.113.44")).await;
    let failing = spawn_dns(|_name, _qtype| Some(MockReply::Rcode(2))).await;
    let dispatcher = dispatcher_for(&config_with(
        DnsConfig::default(),
        SnifferConfig::default(),
        Vec::new(),
    ))
    .await;

    let dns = DnsConfig {
        nameserver: vec![
            format!("127.0.0.1:{}", silent.addr.port()),
            format!("127.0.0.1:{}", fast.addr.port()),
        ],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let started = Instant::now();
    let response = resolver
        .answer(&a_query("race.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("race");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("198.51.100.44".parse().unwrap())
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "elapsed {:?}",
        started.elapsed()
    );

    let dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", failing.addr.port())],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("fail.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("servfail");
    assert_eq!(response[3] & 0x0f, 2);

    // Non-A/AAAA goes only to the main nameserver; fallback is never queried.
    let fallback_before = fallback.queries.load(Ordering::SeqCst);
    let dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", fast.addr.port())],
        fallback: vec![format!("127.0.0.1:{}", fallback.addr.port())],
        fallback_filter: FallbackFilter {
            geoip: false,
            geoip_code: "cn".into(),
            ipcidr: vec!["198.51.100.0/24".into()],
            domain: Vec::new(),
        },
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let txt = build_query(0x3333, "txt.example", 16).expect("txt query");
    let response = resolver
        .answer(&txt, &dispatcher, UDP_LIMIT)
        .await
        .expect("txt");
    assert_eq!(response[3] & 0x0f, 0);
    assert_eq!(fallback.queries.load(Ordering::SeqCst), fallback_before);
}

#[tokio::test]
async fn direct_and_proxy_resolver_roles_select_their_servers() {
    let default = spawn_dns(answer_server("10.0.0.3")).await;
    let direct = spawn_dns(answer_server("10.0.0.1")).await;
    let proxy = spawn_dns(answer_server("10.0.0.2")).await;
    let special = spawn_dns(answer_server("10.0.0.4")).await;
    let corp = spawn_dns(answer_server("10.0.0.5")).await;
    let dispatcher = dispatcher_for(&config_with(
        DnsConfig::default(),
        SnifferConfig::default(),
        Vec::new(),
    ))
    .await;
    let dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", default.addr.port())],
        direct_nameserver: vec![format!("127.0.0.1:{}", direct.addr.port())],
        proxy_server_nameserver: vec![format!("127.0.0.1:{}", proxy.addr.port())],
        proxy_server_nameserver_policy: BTreeMap::from([(
            "+.special.example".to_owned(),
            vec![format!("127.0.0.1:{}", special.addr.port())],
        )]),
        nameserver_policy: BTreeMap::from([(
            "+.corp.example".to_owned(),
            vec![format!("127.0.0.1:{}", corp.addr.port())],
        )]),
        direct_nameserver_follow_policy: true,
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    assert_eq!(
        resolver
            .resolve_direct_host("node.example", &dispatcher)
            .await,
        Some("10.0.0.1".parse().unwrap())
    );
    assert_eq!(
        resolver
            .resolve_proxy_host("node.example", &dispatcher)
            .await,
        Some("10.0.0.2".parse().unwrap())
    );
    assert_eq!(
        resolver
            .resolve_proxy_host("a.special.example", &dispatcher)
            .await,
        Some("10.0.0.4".parse().unwrap())
    );
    assert_eq!(
        resolver
            .resolve_direct_host("a.corp.example", &dispatcher)
            .await,
        Some("10.0.0.5".parse().unwrap())
    );
}

#[tokio::test]
async fn enhanced_modes_mapping_filters_and_hot_reload() {
    let real = spawn_dns(|_name, qtype| {
        if qtype == TYPE_AAAA {
            Some(MockReply::Addresses(Vec::new(), 60))
        } else {
            Some(answer_ip("198.51.100.7"))
        }
    })
    .await;
    let dispatcher = dispatcher_for(&config_with(
        DnsConfig::default(),
        SnifferConfig::default(),
        Vec::new(),
    ))
    .await;

    // normal: answer cache only, no IP-to-domain mapping.
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::Normal,
        nameserver: vec![format!("127.0.0.1:{}", real.addr.port())],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("normal.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("normal");
    let ip = first_ip(&response, TYPE_A).expect("ip");
    assert_eq!(ip, "198.51.100.7".parse::<IpAddr>().unwrap());
    assert!(resolver.domain_for(ip).is_none());

    // redir-host: mapping has no TTL expiry.
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::RedirHost,
        nameserver: vec![format!("127.0.0.1:{}", real.addr.port())],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("mapped.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("redir-host");
    let ip = first_ip(&response, TYPE_A).expect("ip");
    assert_eq!(resolver.domain_for(ip).as_deref(), Some("mapped.example"));

    // fake-ip blacklist filter returns the real answer for filtered names.
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        nameserver: vec![format!("127.0.0.1:{}", real.addr.port())],
        fake_ip_filter: vec!["+.real.example".into()],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let filtered = resolver
        .answer(&a_query("a.real.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("filtered");
    assert_eq!(
        first_ip(&filtered, TYPE_A),
        Some("198.51.100.7".parse().unwrap())
    );
    let fake = resolver
        .answer(&a_query("fake.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("fake");
    let fake_ip = first_ip(&fake, TYPE_A).expect("fake ip");
    let IpAddr::V4(fake_v4) = fake_ip else {
        panic!("v4 fake");
    };
    assert_eq!(fake_v4.octets()[..2], [198, 18]);
    assert_eq!(
        resolver.domain_for(fake_ip).as_deref(),
        Some("fake.example")
    );

    // Hot reload clears answers but preserves the fake pool/mapping unless range changes.
    let generation = resolver.cache_generation();
    let mut reloaded = dns.clone();
    reloaded.nameserver = vec![format!("127.0.0.1:{}", real.addr.port())];
    resolver.reload(&reloaded, &BTreeMap::new(), ResourceProfile::Soft);
    assert!(resolver.cache_generation() > generation);
    assert_eq!(
        resolver.fake_domain(fake_ip).as_deref(),
        Some("fake.example")
    );
    let mut range_changed = dns.clone();
    range_changed.fake_ip_range = "198.19.0.1/16".into();
    resolver.reload(&range_changed, &BTreeMap::new(), ResourceProfile::Soft);
    assert!(resolver.fake_domain(fake_ip).is_none());
    let next = resolver
        .answer(&a_query("fake.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("new range");
    let next_ip = first_ip(&next, TYPE_A).expect("new fake");
    let IpAddr::V4(next_v4) = next_ip else {
        panic!("v4 fake");
    };
    assert_eq!(next_v4.octets()[..2], [198, 19]);

    // fake-ip-disable-mapping keeps the pool but records no IP mapping.
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        fake_ip_disable_mapping: true,
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("nomap.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("nomap");
    let ip = first_ip(&response, TYPE_A).expect("nomap ip");
    assert_eq!(resolver.fake_domain(ip).as_deref(), Some("nomap.example"));
    assert!(resolver.domain_for(ip).is_none());

    // whitelist mode only fakes matching domains; others use the real answer.
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        nameserver: vec![format!("127.0.0.1:{}", real.addr.port())],
        fake_ip_filter: vec!["+.listed.example".into()],
        fake_ip_filter_mode: FakeIpFilterMode::Whitelist,
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let listed = resolver
        .answer(&a_query("a.listed.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("listed");
    let IpAddr::V4(listed_ip) = first_ip(&listed, TYPE_A).expect("listed ip") else {
        panic!("v4");
    };
    assert_eq!(listed_ip.octets()[..2], [198, 18]);
    let unlisted = resolver
        .answer(&a_query("other.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("unlisted");
    assert_eq!(
        first_ip(&unlisted, TYPE_A),
        Some("198.51.100.7".parse().unwrap())
    );
}

async fn echo_origin() -> SocketAddr {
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
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
    let addr = listener.local_addr().expect("http addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong")
                    .await;
            });
        }
    });
    addr
}

async fn socks5_connect(
    proxy: SocketAddr,
    ip: IpAddr,
    port: u16,
) -> std::io::Result<(TcpStream, u8)> {
    let mut stream = TcpStream::connect(proxy).await?;
    stream.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).await?;
    let IpAddr::V4(v4) = ip else {
        panic!("v4 target");
    };
    let mut request = vec![0x05, 0x01, 0x00, 0x01];
    request.extend_from_slice(&v4.octets());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;
    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await?;
    Ok((stream, reply[1]))
}

#[tokio::test]
async fn local_proxy_fake_ip_prehandle_routes_domain_rule_and_rejects_missing_mapping() {
    let origin = echo_origin().await;
    let dns_mock = spawn_dns(answer_server("127.0.0.1")).await;
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        direct_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        proxy_server_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        ..DnsConfig::default()
    };
    let config = config_with(
        dns,
        SnifferConfig::default(),
        vec![
            "IP-CIDR,127.0.0.0/8,DIRECT".into(),
            "DOMAIN-SUFFIX,cdn.example,DIRECT".into(),
            "MATCH,REJECT".into(),
        ],
    );
    let snapshot = crate::config::build_routing_snapshot_with_protector(
        &config,
        ResourceProfile::Soft,
        None,
        Some(Arc::new(NoopProtector)),
    )
    .await
    .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::with_config(
        &config.dns,
        &BTreeMap::new(),
        &config.sniffer,
        &config.diagnostics,
        ResourceProfile::Soft,
    ));
    let metrics = Arc::new(Metrics::new());
    let proxy = local_proxy::spawn(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Arc::clone(&metrics),
    )
    .await
    .expect("spawn proxy");

    let answer = resolver
        .answer(&a_query("edge.cdn.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("fake answer");
    let fake_ip = first_ip(&answer, TYPE_A).expect("fake ip");
    let (mut stream, status) = socks5_connect(proxy.local_addr(), fake_ip, origin.port())
        .await
        .expect("connect");
    assert_eq!(status, 0);
    stream.write_all(b"hello").await.unwrap();
    let mut back = [0u8; 5];
    stream.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hello");
    drop(stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(metrics.snapshot().direct_flows, 1);

    // In-range fake address without a live mapping is refused.
    let missing = "198.18.9.9".parse::<IpAddr>().unwrap();
    let (_stream, status) = socks5_connect(proxy.local_addr(), missing, origin.port())
        .await
        .expect("connect missing");
    assert_eq!(status, 2);

    // Out-of-range real IPs pass preHandle and match IP rules normally.
    let (mut real_stream, status) = socks5_connect(
        proxy.local_addr(),
        "127.0.0.1".parse().unwrap(),
        origin.port(),
    )
    .await
    .expect("connect real");
    assert_eq!(status, 0);
    real_stream.write_all(b"real").await.unwrap();
    let mut back = [0u8; 4];
    real_stream.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"real");
    drop(real_stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(metrics.snapshot().direct_flows, 2);
    proxy.shutdown().await;
}

#[tokio::test]
async fn local_proxy_sniffer_recovers_shared_cdn_host_and_reject_timing() {
    let origin = http_origin().await;
    let dns_mock = spawn_dns(answer_server("127.0.0.1")).await;
    let sniffer = SnifferConfig {
        enable: true,
        sniff: SnifferProtocols {
            tls: SnifferProtocol::default(),
            http: SnifferProtocol {
                ports: Some(vec![origin.port()]),
                override_destination: None,
            },
        },
        ..SnifferConfig::default()
    };
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::RedirHost,
        nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        direct_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        proxy_server_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        ..DnsConfig::default()
    };
    let config = config_with(
        dns.clone(),
        sniffer.clone(),
        vec![
            "DOMAIN,allowed.example,DIRECT".into(),
            "MATCH,REJECT".into(),
        ],
    );
    let snapshot = crate::config::build_routing_snapshot_with_protector(
        &config,
        ResourceProfile::Soft,
        None,
        Some(Arc::new(NoopProtector)),
    )
    .await
    .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::with_config(
        &dns,
        &BTreeMap::new(),
        &sniffer,
        &DiagnosticsConfig::default(),
        ResourceProfile::Soft,
    ));
    let metrics = Arc::new(Metrics::new());
    let proxy = local_proxy::spawn(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Arc::clone(&metrics),
    )
    .await
    .expect("spawn proxy");

    // Seed a wrong mapping for the shared IP; sniffed Host must override it.
    let seeded = resolver
        .answer(&a_query("wrong.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("seed");
    assert_eq!(
        first_ip(&seeded, TYPE_A),
        Some("127.0.0.1".parse().unwrap())
    );
    let (mut stream, status) = socks5_connect(
        proxy.local_addr(),
        "127.0.0.1".parse().unwrap(),
        origin.port(),
    )
    .await
    .expect("connect");
    assert_eq!(status, 0);
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n")
        .await
        .unwrap();
    let mut response = [0u8; 64];
    let n = stream.read(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response[..n]);
    assert!(text.contains("pong"), "{text}");
    drop(stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(metrics.snapshot().direct_flows, 1);

    // DoH-style flow with no local DNS mapping still recovers the host by sniffing.
    resolver.clear();
    let (mut doh_stream, status) = socks5_connect(
        proxy.local_addr(),
        "127.0.0.1".parse().unwrap(),
        origin.port(),
    )
    .await
    .expect("connect doh");
    assert_eq!(status, 0);
    doh_stream
        .write_all(b"GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n")
        .await
        .unwrap();
    let mut doh_response = [0u8; 64];
    let n = doh_stream.read(&mut doh_response).await.unwrap();
    let text = String::from_utf8_lossy(&doh_response[..n]);
    assert!(text.contains("pong"), "{text}");
    drop(doh_stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(metrics.snapshot().direct_flows, 2);

    // Reject may read the sniff prefix, then closes without dialing.
    let reject_config = config_with(dns.clone(), sniffer.clone(), vec!["MATCH,REJECT".into()]);
    let reject_snapshot = crate::config::build_routing_snapshot_with_protector(
        &reject_config,
        ResourceProfile::Soft,
        None,
        Some(Arc::new(NoopProtector)),
    )
    .await
    .expect("reject snapshot");
    let reject_dispatcher = Arc::new(Dispatcher::new(reject_snapshot));
    let reject_metrics = Arc::new(Metrics::new());
    let reject_proxy = local_proxy::spawn(
        "127.0.0.1:0".parse().unwrap(),
        reject_dispatcher,
        Arc::clone(&resolver),
        Arc::clone(&reject_metrics),
    )
    .await
    .expect("spawn reject proxy");
    let (mut rejected, status) = socks5_connect(
        reject_proxy.local_addr(),
        "127.0.0.1".parse().unwrap(),
        origin.port(),
    )
    .await
    .expect("connect reject");
    assert_eq!(status, 0);
    rejected
        .write_all(b"GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 8];
    let n = rejected.read(&mut buf).await.unwrap_or(0);
    assert_eq!(n, 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(reject_metrics.snapshot().rejected_flows, 1);
    proxy.shutdown().await;
    reject_proxy.shutdown().await;
}

#[tokio::test]
async fn flow_decision_flag_reloads_and_is_off_by_default() {
    let dns = DnsConfig::default();
    let resolver = resolver_for(&dns, &BTreeMap::new());
    assert!(!resolver.flow_decisions_enabled());
    resolver.reload_diagnostics(&DiagnosticsConfig {
        flow_decisions: true,
    });
    assert!(resolver.flow_decisions_enabled());
    resolver.reload_diagnostics(&DiagnosticsConfig::default());
    assert!(!resolver.flow_decisions_enabled());
}

#[tokio::test]
async fn snapshot_proxy_resolution_uses_policy_and_default_nameserver() {
    let mock = spawn_dns(|name, qtype| {
        if qtype == TYPE_AAAA {
            return Some(MockReply::Addresses(Vec::new(), 60));
        }
        match name {
            "dns.node.internal" | "node.example" => Some(answer_ip("127.0.0.1")),
            _ => Some(answer_ip("127.0.0.2")),
        }
    })
    .await;
    let mut config = config_with(DnsConfig::default(), SnifferConfig::default(), Vec::new());
    config.dns.default_nameserver = vec![format!("127.0.0.1:{}", mock.addr.port())];
    config.dns.proxy_server_nameserver = vec![format!("127.0.0.1:{}", mock.addr.port())];
    config.dns.proxy_server_nameserver_policy = BTreeMap::from([(
        "+.node.example".to_owned(),
        vec![format!("dns.node.internal:{}", mock.addr.port())],
    )]);
    let address = crate::config::resolve_address(&config, "node.example:8443")
        .await
        .expect("proxy resolution");
    assert_eq!(address, "127.0.0.1:8443".parse::<SocketAddr>().unwrap());
    assert!(mock.queries.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn flow_decisions_log_matched_rule_and_rebuild_deleted_log() {
    let origin = echo_origin().await;
    let dns_mock = spawn_dns(answer_server("127.0.0.1")).await;
    let mut config = config_with(
        DnsConfig {
            enhanced_mode: DnsEnhancedMode::FakeIp,
            nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
            direct_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
            ..DnsConfig::default()
        },
        SnifferConfig::default(),
        vec![
            "DOMAIN-SUFFIX,cdn.example,DIRECT".into(),
            "MATCH,REJECT".into(),
        ],
    );
    config.diagnostics.flow_decisions = true;
    let log_dir = std::env::temp_dir().join(format!(
        "xp-client-flow-log-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let log_path = log_dir.join("xp-client.log");
    crate::client_log::init_log_file(log_path.clone(), 1024 * 1024).expect("init log");
    let snapshot = crate::config::build_routing_snapshot_with_protector(
        &config,
        ResourceProfile::Soft,
        None,
        Some(Arc::new(NoopProtector)),
    )
    .await
    .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::with_config(
        &config.dns,
        &BTreeMap::new(),
        &config.sniffer,
        &config.diagnostics,
        ResourceProfile::Soft,
    ));
    let metrics = Arc::new(Metrics::new());
    let proxy = local_proxy::spawn(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Arc::clone(&metrics),
    )
    .await
    .expect("spawn proxy");
    let answer = resolver
        .answer(&a_query("edge.cdn.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("fake answer");
    let fake_ip = first_ip(&answer, TYPE_A).expect("fake ip");
    let (mut stream, status) = socks5_connect(proxy.local_addr(), fake_ip, origin.port())
        .await
        .expect("connect");
    assert_eq!(status, 0);
    stream.write_all(b"hello").await.unwrap();
    let mut back = [0u8; 5];
    stream.read_exact(&mut back).await.unwrap();
    drop(stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let first_log = std::fs::read_to_string(&log_path).expect("read log");
    assert!(first_log.contains("flow inbound=SOCKS5"), "{first_log}");
    assert!(first_log.contains("host=edge.cdn.example"), "{first_log}");
    assert!(first_log.contains("rule=local:1"), "{first_log}");
    assert!(first_log.contains("via=DIRECT"), "{first_log}");

    std::fs::remove_file(&log_path).expect("unlink log");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (mut stream, status) = socks5_connect(proxy.local_addr(), fake_ip, origin.port())
        .await
        .expect("connect again");
    assert_eq!(status, 0);
    stream.write_all(b"again").await.unwrap();
    let mut back = [0u8; 5];
    stream.read_exact(&mut back).await.unwrap();
    drop(stream);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let rebuilt = std::fs::read_to_string(&log_path).expect("rebuilt log");
    assert!(rebuilt.contains("flow inbound=SOCKS5"), "{rebuilt}");
    proxy.shutdown().await;
    let _ = std::fs::remove_dir_all(&log_dir);
}
