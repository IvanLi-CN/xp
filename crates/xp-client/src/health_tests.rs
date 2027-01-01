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
        direct_dns_upstream: "1.1.1.1:53".parse().unwrap(),
        endpoint_key: None,
        endpoint_fingerprints: BTreeMap::new(),
        endpoint_labels: BTreeMap::new(),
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
        next_due.insert(key.clone(), t0 + Duration::from_secs(key.interval_secs));
    }

    // At t0 + 30s without touching Short, lazy Short skips and does not trigger Main.
    let t30 = t0 + Duration::from_secs(30);
    let at_30 = collect_due_batch(&snap, &mut next_due, t30);
    assert!(
        at_30.targets.is_empty(),
        "untouched lazy 30s group must skip"
    );
    let short_key = initial
        .periodic_keys
        .iter()
        .find(|key| key.group_name == "Short")
        .expect("Short schedule key");
    assert_eq!(
        next_due.get(short_key),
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

    // "connection refused" must NOT bypass max-failed-times.
    snap.rules.groups.on_dial_failed(
        &chain,
        "os error: connection refused",
        base + Duration::from_secs(1),
    );
    assert!(
        snap.rules.groups.health().take_urgent_groups().is_empty(),
        "connection refused must not trigger immediate recheck"
    );
    // 4 more failures inside the window reach max-failed-times (5) and trigger.
    for i in 1..5 {
        snap.rules.groups.on_dial_failed(
            &chain,
            "os error: connection refused",
            base + Duration::from_secs(1) + Duration::from_millis(i * 200),
        );
    }
    assert_eq!(
        snap.rules.groups.health().take_urgent_groups(),
        BTreeSet::from(["FB".to_owned()])
    );
}

#[tokio::test]
async fn probe_http_flow_returns_ok_without_waiting_for_eof() {
    let (client, mut server) = tokio::io::duplex(4096);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        let mut req = Vec::new();
        server.read_to_end(&mut req).await.expect("client EOF");
        server
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write response");
        // Keep the connection open until the probe has already returned.
        let _ = done_rx.await;
    });
    let ok = tokio::time::timeout(
        Duration::from_millis(500),
        probe_http_flow(
            Box::new(client),
            "http://www.gstatic.com/generate_204",
            "www.gstatic.com",
        ),
    )
    .await
    .expect("probe must not block waiting for server FIN");
    let _ = done_tx.send(());
    server_task.await.expect("server task");
    assert!(ok);
}

#[test]
fn record_probe_debounces_three_consecutive_failures_and_recovers_on_one_success() {
    let url = "https://www.gstatic.com/generate_204";
    let health = crate::policy_groups::HealthRegistry::default();
    assert!(health.alive_for_url("ep_a", Some(url)));
    // Failure 1 and 2 stay healthy and request fast rechecks.
    assert!(health.record_probe("ep_a", url, false, 4_000));
    assert!(health.alive_for_url("ep_a", Some(url)));
    assert!(health.record_probe("ep_a", url, false, 4_000));
    assert!(health.alive_for_url("ep_a", Some(url)));
    // One success resets consecutive failures.
    assert!(!health.record_probe("ep_a", url, true, 120));
    assert!(health.alive_for_url("ep_a", Some(url)));
    assert_eq!(health.endpoint("ep_a", Some(url)).unwrap().latency_ms, 120);
    // Three consecutive failures mark unhealthy and stop requesting fast rechecks.
    assert!(health.record_probe("ep_a", url, false, 4_000));
    assert!(health.record_probe("ep_a", url, false, 4_000));
    assert!(!health.record_probe("ep_a", url, false, 4_000));
    assert!(!health.alive_for_url("ep_a", Some(url)));
    // Single success restores immediately.
    assert!(!health.record_probe("ep_a", url, true, 95));
    assert!(health.alive_for_url("ep_a", Some(url)));
}

#[test]
fn tiered_fallback_prefers_inner_group_and_recovers_all_skipped_leaves() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "us3-reality".into(),
            name: "us3-reality".into(),
        },
        PolicyEndpoint {
            id: "us3-hy2".into(),
            name: "us3-hy2".into(),
        },
        PolicyEndpoint {
            id: "us2-reality".into(),
            name: "us2-reality".into(),
        },
    ];
    let groups = vec![
        mk_group(
            "🛬 us3",
            GroupType::Fallback,
            &["us3-reality", "us3-hy2"],
            Some(url),
            Some(60),
        ),
        mk_group(
            "🔒 高质量",
            GroupType::Select,
            &["🛬 us3", "us2-reality"],
            None,
            None,
        ),
        mk_group(
            "🤯 落地",
            GroupType::UrlTest,
            &["us2-reality"],
            Some(url),
            Some(300),
        ),
        mk_group(
            "💎 高质量",
            GroupType::Fallback,
            &["🔒 高质量", "🤯 落地"],
            Some(url),
            Some(300),
        ),
    ];
    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::from([("🔒 高质量".to_owned(), "🛬 us3".to_owned())]),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("us3-reality"),
            legacy_server: false,
        },
    )
    .expect("compile");
    let health = compiled.health();
    health.record("us2-reality", url, true, 180);

    // 1-2 failures on us3-reality stay on us3-reality.
    assert!(health.record_probe("us3-reality", url, false, 4_000));
    assert!(health.record_probe("us3-reality", url, false, 4_000));
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("💎 高质量".into())),
        ResolvedTarget::Endpoint("us3-reality".into())
    );

    // 3rd failure switches inner 🛬 us3 to us3-hy2; outer stays on 🔒 高质量.
    assert!(!health.record_probe("us3-reality", url, false, 4_000));
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("💎 高质量".into())),
        ResolvedTarget::Endpoint("us3-hy2".into())
    );

    // 3 failures on us3-hy2 too -> outer falls back to 🤯 落地 (us2-reality).
    assert!(health.record_probe("us3-hy2", url, false, 4_000));
    assert!(health.record_probe("us3-hy2", url, false, 4_000));
    assert!(!health.record_probe("us3-hy2", url, false, 4_000));
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("💎 高质量".into())),
        ResolvedTarget::Endpoint("us2-reality".into())
    );

    // Even while 🛬 us3 is lazy and skipped, outer probes BOTH us3-reality and us3-hy2.
    let target_ids: BTreeSet<String> = compiled
        .direct_probe_targets_for_group("💎 高质量")
        .into_iter()
        .map(|t| t.endpoint_id)
        .collect();
    assert!(target_ids.contains("us3-reality"), "{target_ids:?}");
    assert!(target_ids.contains("us3-hy2"), "{target_ids:?}");
    assert!(target_ids.contains("us2-reality"), "{target_ids:?}");

    // Single successful probe on us3-hy2 restores 💎 高质量 back to 🔒 高质量 -> 🛬 us3.
    assert!(!health.record_probe("us3-hy2", url, true, 160));
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("💎 高质量".into())),
        ResolvedTarget::Endpoint("us3-hy2".into())
    );
}

#[test]
fn target_rejected_does_not_trigger_dial_failure_recheck() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![PolicyEndpoint {
        id: "ep_a".into(),
        name: "a".into(),
    }];
    let mut fb = mk_group("FB", GroupType::Fallback, &["ep_a"], Some(url), Some(300));
    fb.max_failed_times = Some(1);
    let snap = empty_snapshot(vec![fb], endpoints);
    let dispatcher = Dispatcher::new(empty_snapshot(vec![], vec![]));
    let chain = vec!["FB".to_owned()];
    let res = dispatcher.handle_pool_dial_result(
        &snap,
        &chain,
        Err(xp_transport::TransportError::TargetRejected(
            "connection refused".into(),
        )),
    );
    assert!(res.is_err());
    assert!(
        snap.rules.groups.health().take_urgent_groups().is_empty(),
        "TargetRejected must be treated as healthy tunnel"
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

fn probe_target(endpoint_id: &str, url: &str) -> ProbeTarget {
    ProbeTarget {
        endpoint_id: endpoint_id.to_owned(),
        endpoint_fingerprint: String::new(),
        url: url.to_owned(),
        interval_secs: 60,
        timeout_ms: 4_000,
    }
}

#[tokio::test]
async fn probe_batches_request_two_fast_rechecks_before_marking_unhealthy() {
    let url = "https://www.gstatic.com/generate_204";
    let health = crate::policy_groups::HealthRegistry::default();
    let target = probe_target("ep_a", url);
    let failing = |_t: ProbeTarget| async { (false, 4_000u64) };

    let first = run_probe_batch(&health, vec![target.clone()], failing).await;
    assert_eq!(first.len(), 1, "first failure schedules a recheck");
    assert!(health.alive_for_url("ep_a", Some(url)));
    let second = run_probe_batch(&health, vec![target.clone()], failing).await;
    assert_eq!(second.len(), 1, "second failure still rechecks");
    assert!(health.alive_for_url("ep_a", Some(url)));
    let third = run_probe_batch(&health, vec![target.clone()], failing).await;
    assert!(third.is_empty(), "the third failure is the confirmed one");
    assert!(!health.alive_for_url("ep_a", Some(url)));

    let ok = run_probe_batch(&health, vec![target], |_t| async { (true, 90u64) }).await;
    assert!(ok.is_empty());
    assert!(health.alive_for_url("ep_a", Some(url)));
}

#[tokio::test]
async fn probe_batches_isolate_failures_per_endpoint() {
    let url = "https://www.gstatic.com/generate_204";
    let health = crate::policy_groups::HealthRegistry::default();
    let targets = vec![probe_target("ok", url), probe_target("bad", url)];
    let rechecks = run_probe_batch(&health, targets, |t| async move {
        (t.endpoint_id == "ok", 50u64)
    })
    .await;
    let ids: Vec<_> = rechecks.iter().map(|t| t.endpoint_id.as_str()).collect();
    assert_eq!(ids, vec!["bad"]);
}

#[test]
fn due_rechecks_merge_into_the_batch_and_future_ones_wait() {
    let url = "https://www.gstatic.com/generate_204";
    let now = Instant::now();
    let mut queue = RecheckQueue::default();
    let mut due = probe_target("due", url);
    due.timeout_ms = 9_000;
    queue.schedule(due, now);
    queue.schedule(probe_target("later", url), now + Duration::from_secs(2));

    let mut targets = vec![probe_target("due", url), probe_target("other", url)];
    queue.merge_due(&mut targets, now);
    let ids: Vec<_> = targets.iter().map(|t| t.endpoint_id.as_str()).collect();
    assert_eq!(ids, vec!["due", "other"]);
    let merged = targets.iter().find(|t| t.endpoint_id == "due").unwrap();
    assert_eq!(merged.timeout_ms, 9_000, "the longer timeout wins");
    assert_eq!(queue.next_due(), Some(now), "kept until batch completes");
    queue.remove_targets(&targets);
    assert_eq!(queue.next_due(), Some(now + Duration::from_secs(2)));

    // Nothing due: the batch is untouched.
    let mut untouched = vec![probe_target("other", url)];
    queue.merge_due(&mut untouched, now);
    assert_eq!(untouched.len(), 1);
}

#[test]
fn scheduling_the_same_target_twice_keeps_the_earlier_due_and_longer_timeout() {
    let url = "https://www.gstatic.com/generate_204";
    let now = Instant::now();
    let mut queue = RecheckQueue::default();
    let mut slow = probe_target("ep", url);
    slow.timeout_ms = 8_000;
    queue.schedule(probe_target("ep", url), now + Duration::from_secs(5));
    queue.schedule(slow, now + Duration::from_secs(2));
    assert_eq!(queue.next_due(), Some(now + Duration::from_secs(2)));
    let mut targets = Vec::new();
    queue.merge_due(&mut targets, now + Duration::from_secs(2));
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].timeout_ms, 8_000);
}

#[test]
fn a_reload_drops_every_queued_recheck() {
    let url = "https://www.gstatic.com/generate_204";
    let now = Instant::now();
    let mut queue = RecheckQueue::default();
    queue.schedule(probe_target("gone", url), now);
    queue.schedule(probe_target("gone-too", url), now + Duration::from_secs(2));
    queue.clear();
    assert_eq!(queue.next_due(), None);
    let mut targets = Vec::new();
    queue.merge_due(&mut targets, now + Duration::from_secs(60));
    assert!(
        targets.is_empty(),
        "a reload must not resurrect stale rechecks"
    );
}

#[test]
fn debounced_failure_on_untested_endpoint_does_not_fabricate_zero_latency() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep_dead".into(),
            name: "dead".into(),
        },
        PolicyEndpoint {
            id: "ep_good".into(),
            name: "good".into(),
        },
    ];
    let groups = vec![mk_group(
        "Auto",
        GroupType::UrlTest,
        &["ep_dead", "ep_good"],
        Some(url),
        Some(300),
    )];
    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep_dead"),
            legacy_server: false,
        },
    )
    .expect("compile");
    let health = compiled.health();
    assert!(!health.record_probe("ep_good", url, true, 80));
    assert!(health.record_probe("ep_dead", url, false, 4_000));
    assert!(health.alive_for_url("ep_dead", Some(url)));
    assert!(
        health.endpoint("ep_dead", Some(url)).is_none(),
        "untested endpoint must not report 0ms latency while debounced"
    );
    assert!(!health.is_known_healthy("ep_dead"));
    assert_eq!(health.any_healthy_latency("ep_dead"), None);
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("Auto".into())),
        ResolvedTarget::Endpoint("ep_good".into()),
        "UrlTest must prefer measured healthy ep_good over debounced untested ep_dead"
    );
}

#[test]
fn tiered_fallback_recovery_preserves_nested_group_test_url() {
    let outer_url = "https://outer.example/generate_204";
    let inner_url = "https://inner.example/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep_inner".into(),
            name: "inner".into(),
        },
        PolicyEndpoint {
            id: "ep_backup".into(),
            name: "backup".into(),
        },
    ];
    let groups = vec![
        mk_group(
            "Inner",
            GroupType::Fallback,
            &["ep_inner"],
            Some(inner_url),
            Some(60),
        ),
        mk_group(
            "Outer",
            GroupType::Fallback,
            &["Inner", "ep_backup"],
            Some(outer_url),
            Some(300),
        ),
    ];
    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep_inner"),
            legacy_server: false,
        },
    )
    .expect("compile");
    let health = compiled.health();
    health.record("ep_backup", outer_url, true, 60);
    health.record("ep_inner", inner_url, false, 4_000);
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("Outer".into())),
        ResolvedTarget::Endpoint("ep_backup".into())
    );
    let targets: BTreeSet<(String, String)> = compiled
        .direct_probe_targets_for_group("Outer")
        .into_iter()
        .map(|t| (t.endpoint_id, t.url))
        .collect();
    assert!(
        targets.contains(&("ep_inner".to_owned(), inner_url.to_owned())),
        "outer recovery probe must use child's test_url: {targets:?}"
    );
    assert!(!health.record_probe("ep_inner", inner_url, true, 55));
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("Outer".into())),
        ResolvedTarget::Endpoint("ep_inner".into())
    );
}

#[test]
fn recheck_queue_removes_targets_resolved_by_earlier_probe() {
    let url = "https://www.gstatic.com/generate_204";
    let now = Instant::now();
    let mut queue = RecheckQueue::default();
    queue.schedule(probe_target("ep_a", url), now + Duration::from_secs(2));
    queue.schedule(probe_target("ep_b", url), now + Duration::from_secs(2));
    queue.remove_targets(&[probe_target("ep_a", url)]);
    let mut targets = Vec::new();
    queue.merge_due(&mut targets, now + Duration::from_secs(5));
    let ids: Vec<&str> = targets.iter().map(|t| t.endpoint_id.as_str()).collect();
    assert_eq!(ids, vec!["ep_b"]);
}

#[test]
fn debounced_failure_on_second_url_does_not_clear_known_unhealthy_or_revive_third_url() {
    let url_a = "https://a.example/generate_204";
    let url_b = "https://b.example/generate_204";
    let url_c = "https://c.example/generate_204";
    let health = crate::policy_groups::HealthRegistry::default();
    health.record("ep", url_a, false, 4_000);
    assert!(health.is_known_unhealthy("ep"));
    assert!(!health.alive_for_url("ep", Some(url_c)));

    assert!(health.record_probe("ep", url_b, false, 4_000));
    assert!(
        !health.alive_for_url("ep", Some(url_b)),
        "failed probe on url_b must not revive endpoint confirmed dead on url_a"
    );
    assert!(
        health.is_known_unhealthy("ep"),
        "debounced failure on url_b must not clear confirmed-unhealthy state"
    );
    assert!(
        !health.alive_for_url("ep", Some(url_c)),
        "debounced failure on url_b must not revive unrelated untested url_c"
    );
    health.record_probe("ep2", url_b, true, 20);
    assert!(health.record_probe("ep2", url_b, false, 4_000));
    assert!(health.alive_for_url("ep2", Some(url_b)));
}

#[test]
fn active_nested_group_probes_use_child_test_url_so_outer_fallback_can_fail_over() {
    let outer_url = "https://outer.example/generate_204";
    let inner_url = "https://inner.example/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep_inner".into(),
            name: "inner".into(),
        },
        PolicyEndpoint {
            id: "ep_backup".into(),
            name: "backup".into(),
        },
    ];
    let groups = vec![
        mk_group(
            "Inner",
            GroupType::Fallback,
            &["ep_inner"],
            Some(inner_url),
            Some(60),
        ),
        mk_group(
            "Outer",
            GroupType::Fallback,
            &["Inner", "ep_backup"],
            Some(outer_url),
            Some(300),
        ),
    ];
    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep_inner"),
            legacy_server: false,
        },
    )
    .expect("compile");
    compiled.health().record("ep_inner", inner_url, true, 50);
    let targets: BTreeSet<(String, String)> = compiled
        .direct_probe_targets_for_group("Outer")
        .into_iter()
        .map(|t| (t.endpoint_id, t.url))
        .collect();
    assert!(
        targets.contains(&("ep_inner".to_owned(), inner_url.to_owned())),
        "active nested group must be probed under child test_url: {targets:?}"
    );
    assert!(
        !targets.contains(&("ep_inner".to_owned(), outer_url.to_owned())),
        "active nested group must not be probed under outer test_url: {targets:?}"
    );
}

#[test]
fn url_test_expands_unhealthy_lazy_fallback_child_for_recovery() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "us3-rel".into(),
            name: "us3-rel".into(),
        },
        PolicyEndpoint {
            id: "us3-hy2".into(),
            name: "us3-hy2".into(),
        },
        PolicyEndpoint {
            id: "hk2-rel".into(),
            name: "hk2-rel".into(),
        },
    ];
    let groups = vec![
        mk_group(
            "🛬 us3",
            GroupType::Fallback,
            &["us3-rel", "us3-hy2"],
            Some(url),
            Some(60),
        ),
        mk_group(
            "🛬 hk2",
            GroupType::Fallback,
            &["hk2-rel"],
            Some(url),
            Some(60),
        ),
        mk_group(
            "🔒 落地",
            GroupType::UrlTest,
            &["🛬 us3", "🛬 hk2"],
            Some(url),
            Some(300),
        ),
    ];
    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("us3-rel"),
            legacy_server: false,
        },
    )
    .expect("compile");
    compiled.health().record("us3-rel", url, false, 4_000);
    compiled.health().record("us3-hy2", url, false, 4_000);
    compiled.health().record("hk2-rel", url, true, 50);
    let ids: BTreeSet<String> = compiled
        .direct_probe_targets_for_group("🔒 落地")
        .into_iter()
        .map(|t| t.endpoint_id)
        .collect();
    assert!(ids.contains("us3-rel"), "{ids:?}");
    assert!(ids.contains("us3-hy2"), "{ids:?}");
    assert!(ids.contains("hk2-rel"), "{ids:?}");
}

#[test]
fn recheck_queue_retain_valid_keeps_unchanged_and_drops_removed_or_changed_fp() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep_keep".into(),
            name: "keep".into(),
        },
        PolicyEndpoint {
            id: "ep_changed".into(),
            name: "changed".into(),
        },
    ];
    let mut snap = empty_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_keep", "ep_changed"],
            Some(url),
            Some(300),
        )],
        endpoints,
    );
    snap.rules.groups.set_endpoint_fingerprints(BTreeMap::from([
        ("ep_keep".to_owned(), "fp-1".to_owned()),
        ("ep_changed".to_owned(), "fp-new".to_owned()),
    ]));
    let now = Instant::now();
    let mut queue = RecheckQueue::default();
    let mut keep = probe_target("ep_keep", url);
    keep.endpoint_fingerprint = "fp-1".to_owned();
    let mut changed = probe_target("ep_changed", url);
    changed.endpoint_fingerprint = "fp-old".to_owned();
    let gone = probe_target("ep_gone", url);
    queue.schedule(keep, now);
    queue.schedule(changed, now);
    queue.schedule(gone, now);
    queue.retain_valid(&snap);
    let mut targets = Vec::new();
    queue.merge_due(&mut targets, now + Duration::from_secs(1));
    let ids: Vec<&str> = targets.iter().map(|t| t.endpoint_id.as_str()).collect();
    assert_eq!(ids, vec!["ep_keep"]);
}
