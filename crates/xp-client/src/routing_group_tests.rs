use super::*;
use std::collections::BTreeSet;

fn group(name: &str, kind: crate::policy_groups::GroupType, proxies: &[&str]) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind,
        proxies: proxies.iter().map(|item| (*item).to_owned()).collect(),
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

fn endpoints() -> Vec<crate::policy_groups::PolicyEndpoint> {
    vec![
        crate::policy_groups::PolicyEndpoint {
            id: "a".into(),
            name: "A".into(),
        },
        crate::policy_groups::PolicyEndpoint {
            id: "b".into(),
            name: "B".into(),
        },
    ]
}

#[test]
fn unavailable_endpoints_are_skipped_in_dynamic_groups() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: vec![group(
            "FB",
            crate::policy_groups::GroupType::Fallback,
            &["b", "a"],
        )],
        rules: vec!["MATCH,FB".into()],
        ..RoutingConfig::default()
    };
    let mut compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: Some("a"),
                legacy_server: false,
            },
        )
        .expect("groups compile");
    compiled
        .groups
        .exclude_unavailable(&BTreeSet::from(["b".to_owned()]));
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("a".into())
    );
}

#[test]
fn nested_group_health_uses_the_outer_test_url() {
    let inner = group(
        "Inner",
        crate::policy_groups::GroupType::Fallback,
        &["a", "b"],
    );
    let mut outer = group(
        "Outer",
        crate::policy_groups::GroupType::Fallback,
        &["Inner", "DIRECT"],
    );
    outer.url = Some("https://example.test/204".into());
    let config = RoutingConfig {
        proxy_groups: vec![inner, outer],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let health = compiled.groups.health();
    health.record("a", "http://www.gstatic.com/generate_204", true, 5);
    health.record("a", "https://example.test/204", false, 5000);
    health.record("b", "https://example.test/204", true, 12);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("Outer".into())),
        ResolvedTarget::Endpoint("b".into())
    );
}

#[test]
fn policy_groups_reject_reserved_endpoint_names_and_collisions() {
    let reserved = [crate::policy_groups::PolicyEndpoint {
        id: "x".into(),
        name: "REJECT".into(),
    }];
    let error = RoutingConfig::default()
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &reserved,
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect_err("reserved name");
    assert!(format!("{error}").contains("reserved"), "{error}");

    let sentinel = [crate::policy_groups::PolicyEndpoint {
        id: crate::policy_groups::DIRECT_PROBE_ID.into(),
        name: "DIRECT-SENTINEL".into(),
    }];
    let error = RoutingConfig::default()
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &sentinel,
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect_err("reserved probe sentinel id");
    assert!(format!("{error}").contains("reserved"), "{error}");

    let collision = RoutingConfig {
        proxy_groups: vec![group("A", crate::policy_groups::GroupType::Select, &["a"])],
        ..RoutingConfig::default()
    };
    let error = collision
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: Some("a"),
                legacy_server: false,
            },
        )
        .expect_err("name collision");
    assert!(format!("{error}").contains("collides"), "{error}");
}

#[test]
fn unavailable_groups_fail_closed_instead_of_direct() {
    let config = RoutingConfig {
        proxy_groups: vec![group(
            "FB",
            crate::policy_groups::GroupType::Fallback,
            &["a", "b"],
        )],
        ..RoutingConfig::default()
    };
    let mut compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: Some("a"),
                legacy_server: false,
            },
        )
        .expect("groups compile");
    compiled
        .groups
        .exclude_unavailable(&BTreeSet::from(["a".to_owned(), "b".to_owned()]));
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Reject
    );

    let nested = RoutingConfig {
        proxy_groups: vec![
            group("Inner", crate::policy_groups::GroupType::Select, &["a"]),
            group(
                "Outer",
                crate::policy_groups::GroupType::Fallback,
                &["Inner"],
            ),
        ],
        ..RoutingConfig::default()
    };
    let mut compiled = nested
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("nested groups compile");
    compiled
        .groups
        .exclude_unavailable(&BTreeSet::from(["a".to_owned()]));
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("Outer".into())),
        ResolvedTarget::Reject
    );
}

#[test]
fn url_test_tolerance_tracks_the_runtime_current_member() {
    let url = "https://example.test/204";
    let mut ut = group("UT", crate::policy_groups::GroupType::UrlTest, &["a", "b"]);
    ut.url = Some(url.into());
    ut.tolerance = Some(10);
    let config = RoutingConfig {
        proxy_groups: vec![ut],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let health = compiled.groups.health();
    health.record("a", url, true, 50);
    health.record("b", url, true, 100);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("a".into())
    );
    // b is within tolerance of the runtime current member a and must not take over yet.
    health.record("b", url, true, 55);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("a".into())
    );
    health.record("b", url, true, 30);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("b".into())
    );
}

#[test]
fn url_test_without_runtime_current_picks_lowest_latency() {
    let url = "https://example.test/204";
    let mut ut = group("UT", crate::policy_groups::GroupType::UrlTest, &["a", "b"]);
    ut.url = Some(url.into());
    ut.tolerance = Some(50);
    let config = RoutingConfig {
        proxy_groups: vec![ut],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let health = compiled.groups.health();
    health.record("a", url, true, 80);
    health.record("b", url, true, 40);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("b".into())
    );
}

#[test]
fn select_group_url_is_not_probed_or_used_for_health() {
    let mut inner = group(
        "Inner",
        crate::policy_groups::GroupType::Select,
        &["a", "b"],
    );
    inner.url = Some("https://select.test/204".into());
    let mut outer = group(
        "Outer",
        crate::policy_groups::GroupType::Fallback,
        &["Inner", "DIRECT"],
    );
    outer.url = Some("https://outer.test/204".into());
    let config = RoutingConfig {
        proxy_groups: vec![inner, outer],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let targets = compiled.groups.probe_targets();
    assert!(
        targets
            .iter()
            .all(|target| target.url != "https://select.test/204"),
        "{targets:?}"
    );
    assert!(
        targets
            .iter()
            .any(|target| target.endpoint_id == "a" && target.url == "https://outer.test/204"),
        "{targets:?}"
    );
    compiled
        .groups
        .health()
        .record("a", "https://outer.test/204", true, 12);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("Outer".into())),
        ResolvedTarget::Endpoint("a".into())
    );
}

#[test]
fn load_balance_readonly_resolution_is_stable() {
    let mut lb = group(
        "LB",
        crate::policy_groups::GroupType::LoadBalance,
        &["a", "b"],
    );
    lb.strategy = Some("round-robin".into());
    let config = RoutingConfig {
        proxy_groups: vec![lb],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let first = compiled.resolve_readonly(&PolicyTarget::Group("LB".into()));
    let second = compiled.resolve_readonly(&PolicyTarget::Group("LB".into()));
    assert_eq!(first, ResolvedTarget::Endpoint("a".into()));
    assert_eq!(second, first);
}

#[test]
fn select_group_prepares_all_fallback_endpoints() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["MATCH,S".into()],
        proxy_groups: vec![group(
            "S",
            crate::policy_groups::GroupType::Select,
            &["a", "b"],
        )],
        group_selections: BTreeMap::from([("S".into(), "b".into())]),
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    assert_eq!(
        compiled.needed_endpoints(RoutingMode::Rule),
        BTreeSet::from(["a".to_owned(), "b".to_owned()])
    );
}

#[test]
fn health_filter_drops_changed_endpoint_records() {
    let health = crate::policy_groups::HealthRegistry::default();
    health.record("a", "https://example.test/204", true, 10);
    health.record("b", "https://example.test/204", true, 20);
    let filtered = health.filtered(&BTreeSet::from(["a".to_owned()]));
    assert!(
        filtered
            .endpoint("a", Some("https://example.test/204"))
            .is_none()
    );
    assert!(
        filtered
            .endpoint("b", Some("https://example.test/204"))
            .is_some()
    );
}

#[test]
fn probe_targets_deduplicate_shared_url_and_keep_shortest_interval() {
    let url = "https://example.test/204";
    let mut first = group("G1", crate::policy_groups::GroupType::UrlTest, &["a"]);
    first.url = Some(url.into());
    first.interval = Some(5);
    first.timeout = Some(500);
    let mut second = group("G2", crate::policy_groups::GroupType::UrlTest, &["a"]);
    second.url = Some(url.into());
    second.interval = Some(30);
    second.timeout = Some(5000);
    let config = RoutingConfig {
        proxy_groups: vec![first, second],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let targets = compiled.groups.probe_targets();
    let matching: Vec<_> = targets
        .iter()
        .filter(|target| target.endpoint_id == "a" && target.url == url)
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].interval_secs, 5);
    assert_eq!(matching[0].timeout_ms, 5000);
}

#[test]
fn fallback_group_uses_probed_direct_health() {
    let url = "https://example.test/204";
    let mut fb = group(
        "FB",
        crate::policy_groups::GroupType::Fallback,
        &["DIRECT", "a"],
    );
    fb.url = Some(url.into());
    let config = RoutingConfig {
        proxy_groups: vec![fb],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let health = compiled.groups.health();
    health.record(crate::policy_groups::DIRECT_PROBE_ID, url, false, 0);
    health.record("a", url, true, 25);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("a".into())
    );
    health.record(crate::policy_groups::DIRECT_PROBE_ID, url, true, 5);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Direct
    );
}
