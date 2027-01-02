//! DNS failover, fallback-filter, and sniffed rule-host regressions.

use crate::config::{DnsConfig, DnsEnhancedMode, FallbackFilter, SnifferConfig};
use crate::dispatch::Dispatcher;
use crate::dns::Resolver;
use crate::dns::UDP_LIMIT;
use crate::dns_codec::{TYPE_A, TYPE_HTTPS, TYPE_SVCB, build_query};
use crate::profile::ResourceProfile;
use crate::routing::{FlowContext, ResolvedTarget};
use crate::test_support::{
    MockReply, a_query, answer_server, config_with, default_dispatcher, dispatcher_for,
    echo_origin, first_ip, resolver_for, spawn_dns, spawn_local_proxy_for_config,
};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn sniffed_rule_host_drives_lazy_geoip_resolution() {
    let mut config = config_with(
        DnsConfig::default(),
        SnifferConfig::default(),
        vec!["GEOIP,CN,DIRECT".into(), "MATCH,REJECT".into()],
    );
    config.routing.geoip = BTreeMap::from([("cn".into(), vec!["203.0.113.0/24".into()])]);
    let dispatcher = dispatcher_for(&config).await;
    let snapshot = dispatcher.snapshot();
    let context = FlowContext {
        dest: None,
        port: 443,
        domain: None,
        sniff_host: Some("cn.example"),
        src: None,
        src_port: None,
        network: "tcp",
        inbound: "TUN",
        process: None,
    };
    let (decision, resolved) = snapshot
        .decide_routed_async(context, |host| async move {
            assert_eq!(host, "cn.example");
            Some("203.0.113.9".parse().unwrap())
        })
        .await;
    assert_eq!(decision.target, ResolvedTarget::Direct);
    assert_eq!(resolved, Some("203.0.113.9".parse().unwrap()));
}

#[tokio::test]
async fn multi_server_race_servfail_and_non_ip_forwarding() {
    let silent = spawn_dns(|_name, _qtype| None).await;
    let fast = spawn_dns(answer_server("198.51.100.44")).await;
    let fallback = spawn_dns(answer_server("203.0.113.44")).await;
    let failing = spawn_dns(|_name, _qtype| Some(MockReply::Rcode(2))).await;
    let dispatcher = default_dispatcher().await;

    let dns = DnsConfig {
        nameserver: vec![
            format!("127.0.0.1:{}", silent.addr.port()),
            format!("127.0.0.1:{}", fast.addr.port()),
        ],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("race.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("race");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("198.51.100.44".parse().unwrap())
    );

    let dns = DnsConfig {
        nameserver: vec![
            format!("127.0.0.1:{}", failing.addr.port()),
            format!("127.0.0.1:{}", fast.addr.port()),
        ],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("race-servfail.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("race servfail");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("198.51.100.44".parse().unwrap())
    );

    let dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", failing.addr.port())],
        fallback: vec![format!("127.0.0.1:{}", fallback.addr.port())],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(
            &a_query("fallback-after-error.example"),
            &dispatcher,
            UDP_LIMIT,
        )
        .await
        .expect("fallback after error");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("203.0.113.44".parse().unwrap())
    );

    let mismatch = spawn_dns(|_name, _qtype| Some(MockReply::Mismatch)).await;
    let dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", mismatch.addr.port())],
        fallback: vec![format!("127.0.0.1:{}", fallback.addr.port())],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("mismatch.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("fallback after mismatch");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("203.0.113.44".parse().unwrap())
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
    assert_eq!(u16::from_be_bytes([response[6], response[7]]), 0);
    assert_eq!(fallback.queries.load(Ordering::SeqCst), fallback_before);
}

#[tokio::test]
async fn multi_server_race_prefers_positive_answer_over_nxdomain() {
    let nxdomain = spawn_dns(|_name, _qtype| Some(MockReply::Rcode(3))).await;
    let positive = spawn_dns(answer_server("198.51.100.55")).await;
    let dns = DnsConfig {
        nameserver: vec![
            format!("127.0.0.1:{}", nxdomain.addr.port()),
            format!("127.0.0.1:{}", positive.addr.port()),
        ],
        ..DnsConfig::default()
    };
    let dispatcher = default_dispatcher().await;
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("race-nxdomain.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("race");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("198.51.100.55".parse().unwrap())
    );
}

#[tokio::test]
async fn svcb_and_https_forward_in_redir_host_mode() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let upstream = spawn_dns(move |_name, qtype| {
        recorded.lock().expect("qtypes").push(qtype);
        Some(MockReply::Addresses(Vec::new(), 60))
    })
    .await;
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::RedirHost,
        nameserver: vec![format!("127.0.0.1:{}", upstream.addr.port())],
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let dispatcher = default_dispatcher().await;
    for qtype in [TYPE_SVCB, TYPE_HTTPS] {
        let query = build_query(0x4444, "svc.example", qtype).expect("query");
        let response = resolver
            .answer(&query, &dispatcher, UDP_LIMIT)
            .await
            .expect("forwarded");
        assert_eq!(response[3] & 0x0f, 0);
    }
    let mut seen = seen.lock().expect("qtypes").clone();
    seen.sort_unstable();
    assert_eq!(seen, vec![TYPE_SVCB, TYPE_HTTPS]);
}

#[tokio::test]
async fn fake_ip_mode_does_not_serve_real_cache_to_dns_clients() {
    use crate::config::DnsEnhancedMode;

    let real = spawn_dns(answer_server("198.51.100.7")).await;
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        nameserver: vec![format!("127.0.0.1:{}", real.addr.port())],
        ..DnsConfig::default()
    };
    let dispatcher = default_dispatcher().await;
    let resolver = resolver_for(&dns, &BTreeMap::new());
    assert_eq!(
        resolver.resolve_ip("fake.example", &dispatcher).await,
        Some("198.51.100.7".parse::<IpAddr>().unwrap())
    );
    assert!(
        resolver
            .cached(&a_query("fake.example"), UDP_LIMIT)
            .is_none()
    );
    let response = resolver
        .answer(&a_query("fake.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("fake answer");
    let ip = first_ip(&response, TYPE_A).expect("fake ip");
    let IpAddr::V4(v4) = ip else {
        panic!("expected IPv4 fake address");
    };
    assert_eq!(v4.octets()[..2], [198, 18]);
}

#[tokio::test]
async fn leaving_fake_ip_clears_pool_and_mapping() {
    use crate::config::DnsEnhancedMode;

    let dispatcher = default_dispatcher().await;
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let answer = resolver
        .answer(&a_query("fake.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("fake");
    let fake_ip = first_ip(&answer, TYPE_A).expect("fake ip");
    assert!(resolver.is_fake_ip(fake_ip));
    let mut redir = dns.clone();
    redir.enhanced_mode = DnsEnhancedMode::RedirHost;
    resolver.reload(&redir, &BTreeMap::new(), ResourceProfile::Soft);
    assert!(!resolver.is_fake_ip(fake_ip));
    assert!(resolver.fake_domain(fake_ip).is_none());
    assert!(resolver.domain_for(fake_ip).is_none());
    resolver.reload(&dns, &BTreeMap::new(), ResourceProfile::Soft);
    assert!(resolver.fake_domain(fake_ip).is_none());
}

#[tokio::test]
async fn switching_to_normal_mode_drops_stale_mappings() {
    use crate::config::DnsEnhancedMode;
    use crate::profile::ResourceProfile;

    let real = spawn_dns(answer_server("198.51.100.7")).await;
    let mut dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::RedirHost,
        nameserver: vec![format!("127.0.0.1:{}", real.addr.port())],
        ..DnsConfig::default()
    };
    let dispatcher = default_dispatcher().await;
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("mapped.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("mapped");
    let ip = first_ip(&response, TYPE_A).expect("ip");
    assert_eq!(resolver.domain_for(ip).as_deref(), Some("mapped.example"));
    dns.enhanced_mode = DnsEnhancedMode::Normal;
    resolver.reload(&dns, &BTreeMap::new(), ResourceProfile::Soft);
    assert!(resolver.domain_for(ip).is_none());
    let _ = resolver
        .answer(&a_query("mapped.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("normal answer");
    assert!(resolver.domain_for(ip).is_none());
    dns.enhanced_mode = DnsEnhancedMode::RedirHost;
    resolver.reload(&dns, &BTreeMap::new(), ResourceProfile::Soft);
    assert!(resolver.domain_for(ip).is_none());
}

#[tokio::test]
async fn geoip_fallback_lookup_is_case_insensitive() {
    let main = spawn_dns(|name, qtype| {
        if qtype == crate::dns_codec::TYPE_AAAA {
            Some(MockReply::Addresses(Vec::new(), 60))
        } else if name == "private.example" {
            Some(MockReply::Addresses(vec!["10.1.2.3".parse().unwrap()], 60))
        } else {
            Some(MockReply::Addresses(
                vec!["203.0.113.5".parse().unwrap()],
                60,
            ))
        }
    })
    .await;
    let fallback = spawn_dns(answer_server("198.51.100.9")).await;
    let dns = DnsConfig {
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
    let dispatcher = default_dispatcher().await;
    let geoip = BTreeMap::from([("CN".to_owned(), vec!["198.51.100.0/24".to_owned()])]);
    let resolver = resolver_for(&dns, &geoip);
    let response = resolver
        .answer(&a_query("foreign.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("foreign");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("198.51.100.9".parse().unwrap())
    );
    let resolver = resolver_for(&dns, &BTreeMap::new());
    let response = resolver
        .answer(&a_query("degraded.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("degraded geoip filter");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("198.51.100.9".parse().unwrap())
    );
    let response = resolver
        .answer(&a_query("private.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("exempt private answer");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("10.1.2.3".parse().unwrap())
    );
    let fallback_queries = fallback.queries.load(Ordering::SeqCst);

    let policy = spawn_dns(answer_server("203.0.113.5")).await;
    let policy_dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", main.addr.port())],
        fallback: vec![format!("127.0.0.1:{}", fallback.addr.port())],
        nameserver_policy: BTreeMap::from([(
            "+.policy.example".to_owned(),
            vec![format!("127.0.0.1:{}", policy.addr.port())],
        )]),
        fallback_filter: FallbackFilter {
            geoip: true,
            geoip_code: "cn".into(),
            ..Default::default()
        },
        ..DnsConfig::default()
    };
    let resolver = resolver_for(&policy_dns, &geoip);
    let response = resolver
        .answer(&a_query("a.policy.example"), &dispatcher, UDP_LIMIT)
        .await
        .expect("policy");
    assert_eq!(
        first_ip(&response, TYPE_A),
        Some("203.0.113.5".parse().unwrap())
    );
    assert!(policy.queries.load(Ordering::SeqCst) >= 1);
    assert_eq!(fallback.queries.load(Ordering::SeqCst), fallback_queries);
}

#[tokio::test]
async fn hostname_nameserver_bootstrap_is_cached_across_queries() {
    use std::sync::atomic::AtomicUsize;

    let bootstrap_a = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&bootstrap_a);
    let mock = spawn_dns(move |name, qtype| {
        if name == "dns.example" {
            if qtype == TYPE_A {
                counter.fetch_add(1, Ordering::SeqCst);
                return Some(MockReply::Addresses(vec!["127.0.0.1".parse().unwrap()], 60));
            }
            return Some(MockReply::Addresses(Vec::new(), 60));
        }
        Some(MockReply::Addresses(
            vec!["198.51.100.44".parse().unwrap()],
            60,
        ))
    })
    .await;
    let dns = DnsConfig {
        nameserver: vec![format!("dns.example:{}", mock.addr.port())],
        default_nameserver: vec![format!("127.0.0.1:{}", mock.addr.port())],
        ..DnsConfig::default()
    };
    let dispatcher = default_dispatcher().await;
    let resolver = resolver_for(&dns, &BTreeMap::new());
    for name in ["a.example", "b.example"] {
        let response = resolver
            .answer(&a_query(name), &dispatcher, UDP_LIMIT)
            .await
            .expect("answer");
        assert_eq!(
            first_ip(&response, TYPE_A),
            Some("198.51.100.44".parse().unwrap())
        );
    }
    assert_eq!(bootstrap_a.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn domestic_geoip_answer_drives_geoip_cn_routing() {
    let domestic = spawn_dns(|name, qtype| {
        if qtype == crate::dns_codec::TYPE_AAAA {
            return Some(MockReply::Addresses(Vec::new(), 60));
        }
        if name == "cn.example" {
            Some(MockReply::Addresses(
                vec!["198.51.100.5".parse().unwrap()],
                60,
            ))
        } else {
            Some(MockReply::Addresses(
                vec!["203.0.113.5".parse().unwrap()],
                60,
            ))
        }
    })
    .await;
    let overseas = spawn_dns(answer_server("203.0.113.9")).await;
    let dns = DnsConfig {
        nameserver: vec![format!("127.0.0.1:{}", domestic.addr.port())],
        fallback: vec![format!("127.0.0.1:{}", overseas.addr.port())],
        fallback_filter: FallbackFilter {
            geoip: true,
            geoip_code: "cn".into(),
            ipcidr: Vec::new(),
            domain: Vec::new(),
        },
        ..DnsConfig::default()
    };
    let mut config = config_with(
        dns.clone(),
        SnifferConfig::default(),
        vec!["GEOIP,CN,DIRECT".into(), "MATCH,REJECT".into()],
    );
    config.routing.geoip = BTreeMap::from([("cn".to_owned(), vec!["198.51.100.0/24".to_owned()])]);
    let dispatcher = dispatcher_for(&config).await;
    let resolver = resolver_for(&dns, &config.routing.geoip);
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
    let snapshot = dispatcher.snapshot();
    let direct = FlowContext {
        dest: Some("198.51.100.5".parse().unwrap()),
        port: 443,
        domain: Some("cn.example"),
        sniff_host: None,
        src: None,
        src_port: None,
        network: "tcp",
        inbound: "TUN",
        process: None,
    };
    assert_eq!(snapshot.decide(&direct), ResolvedTarget::Direct);
    let reject = FlowContext {
        dest: Some("203.0.113.9".parse().unwrap()),
        port: 443,
        domain: Some("foreign.example"),
        ..direct
    };
    assert_eq!(snapshot.decide(&reject), ResolvedTarget::Reject);
}

#[tokio::test]
async fn dispatcher_direct_dial_uses_direct_nameserver_resolver() {
    let origin = echo_origin().await;
    let dns_mock = spawn_dns(answer_server("127.0.0.1")).await;
    let dns = DnsConfig {
        direct_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        ..DnsConfig::default()
    };
    let config = config_with(dns.clone(), SnifferConfig::default(), Vec::new());
    let snapshot = crate::config::build_routing_snapshot(&config, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::with_config(
        &dns,
        &BTreeMap::new(),
        &config.sniffer,
        &config.diagnostics,
        ResourceProfile::Soft,
    ));
    dispatcher.set_resolver(Arc::clone(&resolver));
    let snapshot = dispatcher.snapshot();
    let decision = crate::policy_groups::RouteDecision {
        target: ResolvedTarget::Direct,
        dynamic_groups: Vec::new(),
    };
    let mut flow = dispatcher
        .connect_routed_flow(
            &snapshot,
            &xp_transport::Target::new("direct.example", origin.port()),
            &decision,
            None,
        )
        .await
        .expect("direct dial");
    flow.write_all(b"direct-dns").await.unwrap();
    let mut back = [0u8; 10];
    flow.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"direct-dns");
    assert!(dns_mock.queries.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn local_proxy_geoip_cn_direct_uses_lazy_domestic_resolution() {
    let origin = echo_origin().await;
    let dns_mock = spawn_dns(answer_server("127.0.0.1")).await;
    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::RedirHost,
        nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        direct_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        proxy_server_nameserver: vec![format!("127.0.0.1:{}", dns_mock.addr.port())],
        ..DnsConfig::default()
    };
    let mut config = config_with(
        dns.clone(),
        SnifferConfig::default(),
        vec!["GEOIP,CN,DIRECT".into(), "MATCH,REJECT".into()],
    );
    config.routing.geoip = BTreeMap::from([("cn".to_owned(), vec!["127.0.0.0/8".to_owned()])]);
    let resolver = Arc::new(Resolver::with_config(
        &dns,
        &config.routing.geoip,
        &config.sniffer,
        &config.diagnostics,
        ResourceProfile::Soft,
    ));
    let (proxy, _dispatcher, metrics) =
        spawn_local_proxy_for_config(&config, Arc::clone(&resolver), None).await;
    let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
    let request = format!(
        "CONNECT cn.example:{} HTTP/1.1\r\nHost: cn.example:{}\r\n\r\n",
        origin.port(),
        origin.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut header = [0u8; 128];
    let n = stream.read(&mut header).await.unwrap();
    assert!(String::from_utf8_lossy(&header[..n]).contains("200"));
    stream.write_all(b"geoip-cn").await.unwrap();
    let mut back = [0u8; 8];
    stream.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"geoip-cn");
    assert_eq!(metrics.snapshot().direct_flows, 1);
    proxy.shutdown().await;
}
