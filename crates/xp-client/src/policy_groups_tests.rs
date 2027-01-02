use super::*;
use std::collections::BTreeMap;

fn group(name: &str, kind: GroupType, proxies: &[&str]) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind,
        proxies: proxies.iter().map(|p| (*p).to_owned()).collect(),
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

#[test]
fn unpinned_groups_skip_empty_reject_children_but_keep_explicit_reject() {
    let endpoints = vec![PolicyEndpoint {
        id: "ep-hk".to_owned(),
        name: "hk-1".to_owned(),
    }];
    let ctx = PolicyContext {
        endpoints: &endpoints,
        selected_endpoint: Some("ep-hk"),
        legacy_server: false,
    };
    let groups = vec![
        group("EmptyJP", GroupType::Select, &["REJECT"]),
        group("LiveHK", GroupType::Select, &["ep-hk"]),
        group("MainSelect", GroupType::Select, &["EmptyJP", "LiveHK"]),
        group("MainFallback", GroupType::Fallback, &["EmptyJP", "LiveHK"]),
        group("MainUrlTest", GroupType::UrlTest, &["EmptyJP", "LiveHK"]),
        group("AdBlock", GroupType::Select, &["REJECT", "DIRECT"]),
    ];

    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep-hk"),
            legacy_server: false,
        },
    )
    .expect("compile");
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("MainSelect".to_owned())),
        ResolvedTarget::Endpoint("ep-hk".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("MainFallback".to_owned())),
        ResolvedTarget::Endpoint("ep-hk".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("MainUrlTest".to_owned())),
        ResolvedTarget::Endpoint("ep-hk".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("AdBlock".to_owned())),
        ResolvedTarget::Reject
    );

    let mut pinned = BTreeMap::new();
    pinned.insert("MainSelect".to_owned(), "EmptyJP".to_owned());
    let compiled_pinned = CompiledGroups::compile(&groups, &pinned, ctx).expect("compile pinned");
    assert_eq!(
        compiled_pinned.resolve_target_readonly(&PolicyTarget::Group("MainSelect".to_owned())),
        ResolvedTarget::Reject
    );
}

fn dyn_group(name: &str, kind: GroupType, proxies: &[&str], tolerance: Option<u32>) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind,
        proxies: proxies.iter().map(|p| (*p).to_owned()).collect(),
        url: Some("https://www.gstatic.com/generate_204".to_owned()),
        interval: Some(60),
        tolerance,
        timeout: Some(4_000),
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: Some(3),
        hidden: false,
        disable_udp: false,
    }
}

#[test]
fn lock_pins_live_fallback_and_url_test_while_dry_run_switches() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep-a".to_owned(),
            name: "a".to_owned(),
        },
        PolicyEndpoint {
            id: "ep-b".to_owned(),
            name: "b".to_owned(),
        },
    ];
    let groups = vec![
        dyn_group("FB", GroupType::Fallback, &["ep-a", "ep-b"], Some(0)),
        dyn_group("UT", GroupType::UrlTest, &["ep-a", "ep-b"], Some(50)),
    ];
    let locks = BTreeMap::from([
        ("FB".to_owned(), "ep-a".to_owned()),
        ("UT".to_owned(), "ep-a".to_owned()),
    ]);
    let compiled = CompiledGroups::compile_with_locks(
        &groups,
        &BTreeMap::new(),
        &locks,
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep-a"),
            legacy_server: false,
        },
    )
    .expect("compile locked");

    compiled.health().record("ep-a", url, false, 4_000);
    compiled.health().record("ep-b", url, true, 40);

    assert_eq!(
        compiled.resolve_target(&PolicyTarget::Group("FB".to_owned())),
        ResolvedTarget::Endpoint("ep-a".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_dry_run_readonly(&PolicyTarget::Group("FB".to_owned())),
        ResolvedTarget::Endpoint("ep-b".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("UT".to_owned())),
        ResolvedTarget::Endpoint("ep-a".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_dry_run_readonly(&PolicyTarget::Group("UT".to_owned())),
        ResolvedTarget::Endpoint("ep-b".to_owned())
    );
}

#[test]
fn nested_locks_are_ignored_together_in_dry_run_and_dns_stays_pinned() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "us5-reality".to_owned(),
            name: "us5-r".to_owned(),
        },
        PolicyEndpoint {
            id: "us5-hy2".to_owned(),
            name: "us5-h".to_owned(),
        },
        PolicyEndpoint {
            id: "us2-reality".to_owned(),
            name: "us2-r".to_owned(),
        },
    ];
    let groups = vec![
        dyn_group(
            "🛬 us5",
            GroupType::Fallback,
            &["us5-reality", "us5-hy2"],
            Some(0),
        ),
        dyn_group("🤯 落地", GroupType::UrlTest, &["us2-reality"], Some(50)),
        group("🔒 高质量", GroupType::Select, &["🛬 us5"]),
        dyn_group(
            "💎 高质量",
            GroupType::Fallback,
            &["🔒 高质量", "🤯 落地"],
            Some(0),
        ),
        group("🚀 节点选择", GroupType::Select, &["💎 高质量"]),
    ];
    let selections = BTreeMap::from([
        ("🔒 高质量".to_owned(), "🛬 us5".to_owned()),
        ("🚀 节点选择".to_owned(), "💎 高质量".to_owned()),
    ]);
    let locks = BTreeMap::from([
        ("💎 高质量".to_owned(), "🔒 高质量".to_owned()),
        ("🛬 us5".to_owned(), "us5-reality".to_owned()),
    ]);
    let compiled = CompiledGroups::compile_with_locks(
        &groups,
        &selections,
        &locks,
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("us5-reality"),
            legacy_server: false,
        },
    )
    .expect("compile nested locks");

    compiled.health().record("us5-reality", url, false, 4_000);
    compiled.health().record("us5-hy2", url, true, 120);
    compiled.health().record("us2-reality", url, true, 90);

    // Live traffic stays on us5-reality, dry-run falls back inside us5 first.
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("💎 高质量".to_owned())),
        ResolvedTarget::Endpoint("us5-reality".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_dry_run_readonly(&PolicyTarget::Group("💎 高质量".to_owned())),
        ResolvedTarget::Endpoint("us5-hy2".to_owned())
    );

    // Rule-mode DNS stays pinned on the locked path even when health says unhealthy.
    let pools = std::collections::HashMap::from([
        ("us5-reality".to_owned(), ()),
        ("us5-hy2".to_owned(), ()),
        ("us2-reality".to_owned(), ()),
    ]);
    assert_eq!(
        compiled.preferred_rule_dns_endpoint(&pools).as_deref(),
        Some("us5-reality")
    );
    assert!(compiled.is_rule_dns_locked(&pools, "us5-reality"));
    assert!(!compiled.is_rule_dns_locked(&pools, "us2-reality"));

    // Probe targets include both dry-run leaf (us5-hy2) and locked live leaf (us5-reality).
    let probe_ids: BTreeSet<String> = compiled
        .direct_probe_targets_for_group("💎 高质量")
        .into_iter()
        .map(|t| t.endpoint_id)
        .collect();
    assert!(probe_ids.contains("us5-hy2"), "{probe_ids:?}");
    assert!(probe_ids.contains("us5-reality"), "{probe_ids:?}");

    // When both us5 endpoints fail, dry-run falls back to 🤯 落地 while live stays pinned.
    compiled.health().record("us5-hy2", url, false, 4_000);
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("💎 高质量".to_owned())),
        ResolvedTarget::Endpoint("us5-reality".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_dry_run_readonly(&PolicyTarget::Group("💎 高质量".to_owned())),
        ResolvedTarget::Endpoint("us2-reality".to_owned())
    );

    // Unavailable locked member fails closed to Reject while dry-run still sees fallback.
    let mut locked_down = compiled.clone();
    locked_down.exclude_unavailable(&BTreeSet::from(["us5-reality".to_owned()]));
    assert_eq!(
        locked_down.resolve_target_readonly(&PolicyTarget::Group("🛬 us5".to_owned())),
        ResolvedTarget::Reject
    );
    assert_eq!(
        locked_down.resolve_target_dry_run_readonly(&PolicyTarget::Group("🛬 us5".to_owned())),
        ResolvedTarget::Endpoint("us5-hy2".to_owned())
    );
    // Rule-mode DNS must also fail closed to Reject rather than leaking to us2-reality.
    assert_eq!(
        locked_down.preferred_rule_dns_choice(&pools),
        Some(RuleDnsChoice::Reject)
    );
    assert!(
        locked_down.target_blocked_by_unavailable_lock(&PolicyTarget::Group("💎 高质量".into()))
    );

    // Explicit REJECT selected in an available child Select group is NOT unavailable-lock blocked.
    let explicit_groups = vec![
        group("Child", GroupType::Select, &["REJECT", "us2-reality"]),
        dyn_group(
            "Outer",
            GroupType::Fallback,
            &["Child", "us2-reality"],
            Some(0),
        ),
    ];
    let explicit_compiled = CompiledGroups::compile_with_locks(
        &explicit_groups,
        &BTreeMap::from([("Child".to_owned(), "REJECT".to_owned())]),
        &BTreeMap::from([("Outer".to_owned(), "Child".to_owned())]),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("us2-reality"),
            legacy_server: false,
        },
    )
    .expect("compile explicit reject");
    assert!(
        !explicit_compiled.target_blocked_by_unavailable_lock(&PolicyTarget::Group("Outer".into()))
    );
}

#[test]
fn inherited_url_lock_dns_and_backup_fail_closed() {
    let custom_url = "https://cp.cloudflare.com/generate_204";
    let default_url = "http://www.gstatic.com/generate_204";
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep-a".to_owned(),
            name: "a".to_owned(),
        },
        PolicyEndpoint {
            id: "ep-b".to_owned(),
            name: "b".to_owned(),
        },
        PolicyEndpoint {
            id: "ep-c".to_owned(),
            name: "c".to_owned(),
        },
    ];
    let groups = vec![
        ProxyGroup {
            name: "PROXY".to_owned(),
            kind: GroupType::Fallback,
            proxies: vec!["Mid".to_owned()],
            url: Some(custom_url.to_owned()),
            interval: Some(60),
            tolerance: None,
            timeout: Some(2_000),
            default_selected: None,
            strategy: None,
            lazy: false,
            max_failed_times: Some(1),
            hidden: false,
            disable_udp: false,
        },
        ProxyGroup {
            name: "Mid".to_owned(),
            kind: GroupType::LoadBalance,
            proxies: vec!["LockedInner".to_owned(), "ep-b".to_owned()],
            url: None,
            interval: Some(60),
            tolerance: None,
            timeout: Some(2_000),
            default_selected: None,
            strategy: Some("round-robin".to_owned()),
            lazy: false,
            max_failed_times: Some(1),
            hidden: false,
            disable_udp: false,
        },
        ProxyGroup {
            name: "LockedInner".to_owned(),
            kind: GroupType::Fallback,
            proxies: vec!["ep-a".to_owned(), "ep-c".to_owned()],
            url: None,
            interval: Some(60),
            tolerance: None,
            timeout: Some(2_000),
            default_selected: None,
            strategy: None,
            lazy: false,
            max_failed_times: Some(1),
            hidden: false,
            disable_udp: false,
        },
    ];
    let mut compiled = CompiledGroups::compile_with_locks(
        &groups,
        &BTreeMap::new(),
        &BTreeMap::from([("LockedInner".to_owned(), "ep-a".to_owned())]),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep-b"),
            legacy_server: false,
        },
    )
    .expect("compile");
    compiled.health().record("ep-b", default_url, true, 50);
    compiled.health().record("ep-b", custom_url, false, 4_000);
    compiled.exclude_unavailable(&BTreeSet::from(["ep-a".to_owned()]));
    let pools = std::collections::HashMap::from([("ep-b".to_owned(), ()), ("ep-c".to_owned(), ())]);
    assert_eq!(
        compiled.preferred_rule_dns_choice(&pools),
        Some(RuleDnsChoice::Reject)
    );
    assert!(compiled.target_blocked_by_unavailable_lock(&PolicyTarget::Group("PROXY".into())));

    // Locked endpoint absent from pools and backup_rule_dns_endpoint fail closed.
    let partial_pools = std::collections::HashMap::from([("ep-c".to_owned(), ())]);
    let locked_live = CompiledGroups::compile_with_locks(
        &groups,
        &BTreeMap::new(),
        &BTreeMap::from([
            ("PROXY".to_owned(), "Mid".to_owned()),
            ("Mid".to_owned(), "LockedInner".to_owned()),
            ("LockedInner".to_owned(), "ep-a".to_owned()),
        ]),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep-c"),
            legacy_server: false,
        },
    )
    .expect("compile locked live");
    assert_eq!(
        locked_live.preferred_rule_dns_choice(&partial_pools),
        Some(RuleDnsChoice::Reject)
    );
    let full_pools =
        std::collections::HashMap::from([("ep-a".to_owned(), ()), ("ep-c".to_owned(), ())]);
    assert_eq!(
        locked_live.backup_rule_dns_endpoint(&full_pools, "ep-a"),
        None
    );
}

#[test]
fn invalid_group_locks_are_rejected() {
    let endpoints = vec![PolicyEndpoint {
        id: "ep-a".to_owned(),
        name: "a".to_owned(),
    }];
    let groups = vec![
        group("Manual", GroupType::Select, &["ep-a", "DIRECT"]),
        dyn_group("Auto", GroupType::Fallback, &["ep-a"], Some(0)),
    ];
    let ctx = || PolicyContext {
        endpoints: &endpoints,
        selected_endpoint: Some("ep-a"),
        legacy_server: false,
    };

    for (lock_group, lock_member, want) in [
        ("Manual", "ep-a", "not a dynamic group"),
        ("GLOBAL", "ep-a", "unknown group"),
        ("Missing", "ep-a", "unknown group"),
        ("Auto", "DIRECT", "outside its list"),
    ] {
        let locks = BTreeMap::from([(lock_group.to_owned(), lock_member.to_owned())]);
        let err = CompiledGroups::compile_with_locks(&groups, &BTreeMap::new(), &locks, ctx())
            .expect_err("invalid lock must fail");
        assert!(err.to_string().contains(want), "unexpected error: {err}");
    }
}

#[test]
fn custom_match_lock_is_not_bypassed_without_named_primary_or_fallback_groups() {
    use crate::dispatch::{DnsRoute, RoutingSnapshot};
    use crate::routing::{RoutingConfig, RoutingMode};
    use std::sync::Arc;
    use xp_transport::{DialOptions, Pool, Ss2022Spec, TransportSpec};

    let dummy_pool = |port: u16| {
        Arc::new(
            Pool::new(
                TransportSpec::Ss2022(Ss2022Spec {
                    remote: format!("127.0.0.1:{port}").parse().unwrap(),
                    server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                    user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
                }),
                DialOptions::default(),
            )
            .expect("pool"),
        )
    };
    let endpoints = vec![
        PolicyEndpoint {
            id: "ep-a".to_owned(),
            name: "a".to_owned(),
        },
        PolicyEndpoint {
            id: "ep-b".to_owned(),
            name: "b".to_owned(),
        },
    ];
    let groups = vec![dyn_group(
        "CustomEdge",
        GroupType::Fallback,
        &["ep-a", "ep-b"],
        Some(0),
    )];
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        subscription_rules: vec!["MATCH,CustomEdge".to_owned()],
        proxy_groups: groups,
        group_locks: BTreeMap::from([("CustomEdge".to_owned(), "ep-a".to_owned())]),
        ..Default::default()
    };
    let compiled = config
        .compile_with_context(
            crate::profile::ResourceProfile::Soft.max_rules(),
            PolicyContext {
                endpoints: &endpoints,
                selected_endpoint: Some("ep-b"),
                legacy_server: false,
            },
        )
        .expect("compile");
    compiled
        .groups
        .health()
        .record("ep-a", "https://example.test/204", false, 4_000);
    compiled
        .groups
        .health()
        .record("ep-b", "https://example.test/204", true, 50);

    let full_pools = std::collections::HashMap::from([
        ("ep-a".to_owned(), dummy_pool(1)),
        ("ep-b".to_owned(), dummy_pool(2)),
    ]);
    assert_eq!(compiled.groups.preferred_rule_dns_choice(&full_pools), None);
    let snapshot = RoutingSnapshot {
        mode: RoutingMode::Rule,
        rules: compiled,
        pools: full_pools,
        selected_endpoint: Some("ep-b".to_owned()),
        wan_iface: None,
        protector: None,
        dns_upstream: "1.1.1.1:53".parse().unwrap(),
        direct_dns_upstream: "1.1.1.1:53".parse().unwrap(),
        endpoint_key: None,
        endpoint_fingerprints: BTreeMap::new(),
        endpoint_labels: BTreeMap::new(),
    };
    assert_eq!(
        snapshot.dns_route_with_lock(),
        (DnsRoute::Endpoint("ep-a".to_owned()), true)
    );

    // When the locked endpoint has no transport pool, DNS must fail closed to Reject.
    let partial_snapshot = RoutingSnapshot {
        mode: RoutingMode::Rule,
        rules: snapshot.rules,
        pools: std::collections::HashMap::from([("ep-b".to_owned(), dummy_pool(2))]),
        selected_endpoint: Some("ep-b".to_owned()),
        wan_iface: None,
        protector: None,
        dns_upstream: "1.1.1.1:53".parse().unwrap(),
        direct_dns_upstream: "1.1.1.1:53".parse().unwrap(),
        endpoint_key: None,
        endpoint_fingerprints: BTreeMap::new(),
        endpoint_labels: BTreeMap::new(),
    };
    assert_eq!(
        partial_snapshot.dns_route_with_lock(),
        (DnsRoute::Reject, true)
    );

    // An unlocked PROXY group set to DIRECT must not bypass a locked MATCH group either.
    let direct_proxy_cfg = RoutingConfig {
        mode: RoutingMode::Rule,
        subscription_rules: vec!["MATCH,CustomEdge".to_owned()],
        proxy_groups: vec![
            group("PROXY", GroupType::Select, &["DIRECT"]),
            dyn_group(
                "CustomEdge",
                GroupType::Fallback,
                &["ep-a", "ep-b"],
                Some(0),
            ),
        ],
        group_locks: BTreeMap::from([("CustomEdge".to_owned(), "ep-a".to_owned())]),
        ..Default::default()
    };
    let direct_compiled = direct_proxy_cfg
        .compile_with_context(
            crate::profile::ResourceProfile::Soft.max_rules(),
            PolicyContext {
                endpoints: &endpoints,
                selected_endpoint: Some("ep-b"),
                legacy_server: false,
            },
        )
        .expect("compile direct proxy");
    direct_compiled
        .groups
        .health()
        .record("ep-a", "https://example.test/204", false, 4_000);
    direct_compiled
        .groups
        .health()
        .record("ep-b", "https://example.test/204", true, 50);
    let dp_pools = std::collections::HashMap::from([
        ("ep-a".to_owned(), dummy_pool(1)),
        ("ep-b".to_owned(), dummy_pool(2)),
    ]);
    assert_eq!(
        direct_compiled.groups.preferred_rule_dns_choice(&dp_pools),
        None
    );
    let dp_snapshot = RoutingSnapshot {
        mode: RoutingMode::Rule,
        rules: direct_compiled,
        pools: dp_pools,
        selected_endpoint: Some("ep-b".to_owned()),
        wan_iface: None,
        protector: None,
        dns_upstream: "1.1.1.1:53".parse().unwrap(),
        direct_dns_upstream: "1.1.1.1:53".parse().unwrap(),
        endpoint_key: None,
        endpoint_fingerprints: BTreeMap::new(),
        endpoint_labels: BTreeMap::new(),
    };
    assert_eq!(
        dp_snapshot.dns_route_with_lock(),
        (DnsRoute::Endpoint("ep-a".to_owned()), true)
    );
}
