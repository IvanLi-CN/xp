use super::*;
use crate::policy_groups::{CompiledGroups, GroupType, PolicyContext, PolicyEndpoint, ProxyGroup};
use crate::profile::ResourceProfile;
use crate::routing::RoutingMode;
use std::collections::BTreeMap;

fn mk_group(
    name: &str,
    kind: GroupType,
    proxies: &[&str],
    url: Option<&str>,
    interval: Option<u64>,
) -> ProxyGroup {
    ProxyGroup {
        name: name.into(),
        kind,
        proxies: proxies.iter().map(|s| (*s).into()).collect(),
        url: url.map(str::to_owned),
        interval,
        tolerance: Some(0),
        timeout: Some(5_000),
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }
}

fn empty_snapshot(groups: Vec<ProxyGroup>, endpoints: Vec<PolicyEndpoint>) -> RoutingSnapshot {
    let routing = crate::routing::RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: groups,
        rules: vec!["MATCH,DIRECT".into()],
        ..Default::default()
    };
    let compiled = routing
        .compile_with_context(
            ResourceProfile::Soft.max_rules(),
            PolicyContext {
                endpoints: &endpoints,
                selected_endpoint: endpoints.first().map(|e| e.id.as_str()),
                legacy_server: false,
            },
        )
        .expect("compile");
    RoutingSnapshot {
        mode: RoutingMode::Rule,
        rules: compiled,
        pools: HashMap::new(),
        selected_endpoint: endpoints.first().map(|e| e.id.clone()),
        wan_iface: None,
        protector: None,
        dns_upstream: "1.1.1.1:53".parse().unwrap(),
        endpoint_key: None,
        endpoint_fingerprints: BTreeMap::new(),
    }
}

#[tokio::test]
async fn resolve_accepts_bracketed_ipv6_literals() {
    let addresses = resolve("[::1]", 53).await;
    assert_eq!(
        addresses,
        vec![SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            53
        )]
    );
}

#[tokio::test]
async fn probe_addresses_reject_internal_and_non_http_targets() {
    assert!(probe_addresses("http://127.0.0.1:9/").await.is_none());
    assert!(probe_addresses("http://[::1]:9/").await.is_none());
    assert!(probe_addresses("http://10.0.0.1:80/").await.is_none());
    assert!(probe_addresses("file:///etc/passwd").await.is_none());
    assert!(probe_addresses("http://93.184.216.34:80/").await.is_some());
}

#[tokio::test]
async fn probe_http_flow_sends_head_and_shuts_down_before_returning() {
    let (client, mut server) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let mut req = Vec::new();
        server.read_to_end(&mut req).await.expect("client EOF");
        assert!(
            req.starts_with(b"HEAD /generate_204 HTTP/1.1\r\n"),
            "unexpected request: {}",
            String::from_utf8_lossy(&req)
        );
        server
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write response");
        server.shutdown().await.expect("server EOF");
    });
    let ok = probe_http_flow(
        Box::new(client),
        "http://www.gstatic.com/generate_204",
        "www.gstatic.com",
    )
    .await;
    server_task.await.expect("server task");
    assert!(ok);
}

#[test]
fn alive_for_url_defaults_true_so_fallback_stays_on_primary_until_probed_false() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep_a".into(),
            name: "a".into(),
        },
        PolicyEndpoint {
            id: "ep_b".into(),
            name: "b".into(),
        },
    ];
    let groups = vec![mk_group(
        "FB",
        GroupType::Fallback,
        &["ep_a", "ep_b"],
        Some(url),
        None,
    )];
    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep_a"),
            legacy_server: false,
        },
    )
    .expect("compile");
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("ep_a".into())
    );
    compiled.health().record("ep_b", url, true, 40);
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("ep_a".into())
    );
    compiled.health().record("ep_a", url, false, 5_000);
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("ep_b".into())
    );
}

#[test]
fn lazy_groups_skip_periodic_probes_and_isolate_short_interval_groups() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep_a".into(),
            name: "a".into(),
        },
        PolicyEndpoint {
            id: "ep_b".into(),
            name: "b".into(),
        },
    ];
    let groups = vec![
        mk_group(
            "Short",
            GroupType::Fallback,
            &["ep_a", "ep_b"],
            Some(url),
            Some(30),
        ),
        mk_group(
            "Main",
            GroupType::Fallback,
            &["ep_a", "ep_b"],
            Some(url),
            None,
        ),
    ];
    let snap = empty_snapshot(groups, endpoints);
    let mut next_due = HashMap::new();
    let t0 = Instant::now();

    // Initial check probes both groups regardless of lazy.
    let initial = collect_due_batch(&snap, &mut next_due, t0);
    assert!(initial.active_groups.contains("Short"));
    assert!(initial.active_groups.contains("Main"));
    for key in &initial.periodic_keys {
        next_due.insert(key.clone(), t0 + Duration::from_secs(key.2));
    }

    // At t0 + 30s without touching Short, lazy Short skips and does not trigger Main.
    let t30 = t0 + Duration::from_secs(30);
    let at_30 = collect_due_batch(&snap, &mut next_due, t30);
    assert!(
        at_30.targets.is_empty(),
        "untouched lazy 30s group must skip"
    );
    assert_eq!(
        next_due.get(&("Short".into(), url.into(), 30)),
        Some(&(t30 + Duration::from_secs(30)))
    );

    // Touching Main does not wake Short; Main runs only at its own 300s interval.
    let _ = snap
        .rules
        .groups
        .resolve_target_with_chain(&PolicyTarget::Group("Main".into()));
    let at_299 = collect_due_batch(&snap, &mut next_due, t0 + Duration::from_secs(299));
    assert!(!at_299.active_groups.contains("Main"));
    let at_300 = collect_due_batch(&snap, &mut next_due, t0 + Duration::from_secs(300));
    assert!(at_300.active_groups.contains("Main"));
    assert!(!at_300.active_groups.contains("Short"));
}

#[test]
fn on_dial_failed_matches_max_failed_times_window_and_connection_refused() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![PolicyEndpoint {
        id: "ep_a".into(),
        name: "a".into(),
    }];
    let groups = vec![mk_group(
        "FB",
        GroupType::Fallback,
        &["ep_a"],
        Some(url),
        Some(300),
    )];
    let snap = empty_snapshot(groups, endpoints);
    let chain = vec!["FB".to_owned()];
    let t0 = Instant::now();

    // 4 failures inside window do not trigger.
    for i in 0..4 {
        snap.rules
            .groups
            .on_dial_failed(&chain, "timeout", t0 + Duration::from_millis(i * 100));
    }
    assert!(snap.rules.groups.health().take_urgent_groups().is_empty());

    // A success clears the counter.
    snap.rules.groups.on_dial_success(&chain);
    snap.rules
        .groups
        .on_dial_failed(&chain, "timeout", t0 + Duration::from_millis(500));
    assert!(snap.rules.groups.health().take_urgent_groups().is_empty());

    // Outside timeout window resets the counter rather than triggering.
    snap.rules
        .groups
        .on_dial_failed(&chain, "timeout", t0 + Duration::from_secs(10));
    assert!(snap.rules.groups.health().take_urgent_groups().is_empty());

    // 5 failures within 5s window trigger exactly once until finish_urgent_group.
    let base = t0 + Duration::from_secs(20);
    for i in 0..5 {
        snap.rules
            .groups
            .on_dial_failed(&chain, "timeout", base + Duration::from_millis(i * 200));
    }
    assert_eq!(
        snap.rules.groups.health().take_urgent_groups(),
        BTreeSet::from(["FB".to_owned()])
    );
    snap.rules.groups.finish_urgent_group("FB");

    // "connection refused" triggers immediately on first failure.
    snap.rules.groups.on_dial_failed(
        &chain,
        "os error: connection refused",
        base + Duration::from_secs(1),
    );
    assert_eq!(
        snap.rules.groups.health().take_urgent_groups(),
        BTreeSet::from(["FB".to_owned()])
    );
}

#[tokio::test]
async fn direct_probe_requires_http_response_not_bare_tcp_accept() {
    let bare_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind bare listener");
    let bare_addr = bare_listener.local_addr().expect("bare addr");
    let bare_task = tokio::spawn(async move {
        let (mut socket, _) = bare_listener.accept().await.expect("accept bare");
        let _ = socket.shutdown().await;
    });
    let dns = "1.1.1.1:53".parse().unwrap();
    assert!(
        !probe_direct_address(
            bare_addr,
            "http://example.com/generate_204",
            "example.com",
            None,
            dns,
        )
        .await
    );
    bare_task.await.expect("bare task");

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind http listener");
    let http_addr = http_listener.local_addr().expect("http addr");
    let http_task = tokio::spawn(async move {
        let (mut socket, _) = http_listener.accept().await.expect("accept http");
        let mut req = Vec::new();
        socket.read_to_end(&mut req).await.expect("read req");
        assert!(
            req.starts_with(b"HEAD /generate_204 HTTP/1.1\r\n"),
            "unexpected request: {}",
            String::from_utf8_lossy(&req)
        );
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write response");
        let _ = socket.shutdown().await;
    });
    assert!(
        probe_direct_address(
            http_addr,
            "http://example.com/generate_204",
            "example.com",
            None,
            dns,
        )
        .await
    );
    http_task.await.expect("http task");
}

#[tokio::test]
async fn https_literal_ip_probe_rejects_bare_tcp_eof() {
    let bare_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind bare listener");
    let bare_addr = bare_listener.local_addr().expect("bare addr");
    let bare_task = tokio::spawn(async move {
        let (mut socket, _) = bare_listener.accept().await.expect("accept bare");
        let _ = socket.shutdown().await;
    });
    let dns = "1.1.1.1:53".parse().unwrap();
    let url = format!("https://127.0.0.1:{}/generate_204", bare_addr.port());
    assert!(!probe_direct_address(bare_addr, &url, "127.0.0.1", None, dns).await);
    bare_task.await.expect("bare task");
}
