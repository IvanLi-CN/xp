//! DNS failover, fallback-filter, and sniffed rule-host regressions.

use super::dns_integration_tests::{
    MockReply, a_query, answer_server, config_with, dispatcher_for, first_ip, resolver_for,
    spawn_dns,
};
use crate::config::{DnsConfig, FallbackFilter, SnifferConfig};
use crate::dns::UDP_LIMIT;
use crate::dns_codec::{TYPE_A, build_query};
use crate::routing::{FlowContext, ResolvedTarget};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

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
