use super::*;

fn ctx<'a>(ip: &str, port: u16, domain: Option<&'a str>) -> FlowContext<'a> {
    FlowContext {
        dest: Some(ip.parse().expect("ip")),
        port,
        domain,
        src: None,
        src_port: None,
        network: "tcp",
        inbound: "TUN",
        process: None,
    }
}

fn ctx_with<'a>(
    ip: &str,
    port: u16,
    domain: Option<&'a str>,
    src: Option<&str>,
    src_port: Option<u16>,
) -> FlowContext<'a> {
    FlowContext {
        dest: Some(ip.parse().expect("ip")),
        port,
        domain,
        src: src.map(|value| value.parse().expect("src")),
        src_port,
        network: "tcp",
        inbound: "TUN",
        process: None,
    }
}

#[test]
fn defaults_to_global_for_old_documents() {
    let config: RoutingConfig = serde_json::from_str("{}").expect("default");
    assert_eq!(config.mode, RoutingMode::Global);
    assert!(config.rules.is_empty());
}

#[test]
fn matches_domain_ip_and_port_in_order() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: Vec::new(),
        group_selections: BTreeMap::new(),
        rules: vec![
            "DOMAIN-SUFFIX,example.com,PROXY".into(),
            "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve".into(),
            "DST-PORT,443,DIRECT".into(),
            "MATCH,REJECT".into(),
        ],
        subscription_rules: Vec::new(),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("compiles");
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("1.2.3.4", 80, Some("a.example.com"))
        ),
        PolicyTarget::Proxy
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("10.2.3.4", 80, Some("a.example.com"))
        ),
        PolicyTarget::Proxy
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("10.2.3.4", 80, None)),
        PolicyTarget::Direct
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("203.0.113.1", 443, None)),
        PolicyTarget::Direct
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("203.0.113.1", 80, None)),
        PolicyTarget::Reject
    );
    // Modes override the rule table.
    assert_eq!(
        compiled.decide(
            RoutingMode::Direct,
            &ctx("1.2.3.4", 80, Some("a.example.com"))
        ),
        PolicyTarget::Direct
    );
    assert_eq!(
        compiled.decide(RoutingMode::Global, &ctx("10.2.3.4", 80, None)),
        PolicyTarget::Group("GLOBAL".to_owned())
    );
}

#[test]
fn proxy_group_names_normalize_only_in_subscription_rules() {
    let local = RoutingConfig {
        rules: vec!["DOMAIN,example.com,SomeGroup".into()],
        ..RoutingConfig::default()
    };
    assert!(local.compile().is_err());

    let feed = RoutingConfig {
        subscription_rules: vec![
            "DOMAIN,example.com,🚀 节点选择".into(),
            "GEOIP,CN,DIRECT".into(),
            "IP-CIDR,192.168.0.0/16,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = feed.compile().expect("lenient");
    assert_eq!(compiled.subscription_count, 2);
    assert_eq!(compiled.diagnostics.len(), 2);
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("has no loaded database"))
    );
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("mapped to PROXY"))
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("example.com"))),
        PolicyTarget::Proxy
    );
    let pass = RoutingConfig {
        subscription_rules: vec!["DOMAIN,example.com,PASS".into()],
        ..RoutingConfig::default()
    };
    let compiled = pass.compile().expect("lenient");
    assert_eq!(compiled.subscription_count, 0);
    assert!(compiled.diagnostics[0].reason.contains("PASS"));
}

#[test]
fn rejects_rule_after_match_and_accepts_ipv6_cidr() {
    let after = RoutingConfig {
        rules: vec!["MATCH,DIRECT".into(), "DOMAIN,example.com,PROXY".into()],
        ..RoutingConfig::default()
    };
    assert!(after.compile().is_err());
    let auto = RoutingConfig {
        rules: vec!["IP-CIDR,2001:db8::/32,DIRECT".into()],
        ..RoutingConfig::default()
    };
    let compiled = auto.compile().expect("IP-CIDR accepts IPv6");
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("2001:db8::1", 80, None)),
        PolicyTarget::Direct
    );
    let v6 = RoutingConfig {
        rules: vec!["IP-CIDR6,2001:db8::/32,DIRECT".into()],
        ..RoutingConfig::default()
    };
    assert!(v6.compile().is_ok());
}

#[test]
fn domain_suffix_requires_a_label_boundary() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: Vec::new(),
        group_selections: BTreeMap::new(),
        rules: vec![
            "DOMAIN-SUFFIX,example.com,DIRECT".into(),
            "MATCH,PROXY".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("compiles");
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("1.1.1.1", 80, Some("notexample.com"))
        ),
        PolicyTarget::Proxy
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("1.1.1.1", 80, Some("a.example.com"))
        ),
        PolicyTarget::Direct
    );
}

#[test]
fn profile_rule_limit_is_enforced() {
    let local = RoutingConfig {
        rules: vec![
            "DOMAIN,a.example,DIRECT".into(),
            "DOMAIN,b.example,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    };
    assert!(local.compile_with_limit(1).is_err());

    let feed = RoutingConfig {
        subscription_rules: vec![
            "DOMAIN,a.example,PROXY".into(),
            "DOMAIN,b.example,PROXY".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = feed.compile_with_limit(1).expect("lenient");
    assert_eq!(compiled.subscription_count, 1);
    assert!(compiled.diagnostics[0].reason.contains("rule limit 1"));
}

#[test]
fn local_match_terminates_subscription_rules() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: Vec::new(),
        group_selections: BTreeMap::new(),
        rules: vec!["MATCH,DIRECT".into()],
        subscription_rules: vec![
            "DOMAIN,example.com,PROXY".into(),
            "IP-CIDR,203.0.113.0/24,PROXY".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("compiles");
    assert_eq!(compiled.local_count, 1);
    assert_eq!(compiled.subscription_count, 0);
    assert!(!compiled.requires_proxy(RoutingMode::Rule));
    assert_eq!(compiled.diagnostics.len(), 2);
    assert!(
        compiled
            .diagnostics
            .iter()
            .all(|item| item.source == "subscription" && item.reason.contains("after MATCH"))
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("example.com"))
        ),
        PolicyTarget::Direct
    );
}

#[test]
fn local_match_proxy_still_requires_an_endpoint() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: Vec::new(),
        group_selections: BTreeMap::new(),
        rules: vec!["MATCH,PROXY".into()],
        subscription_rules: vec!["DOMAIN,example.com,DIRECT".into()],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("compiles");
    assert!(compiled.requires_proxy(RoutingMode::Rule));
    assert_eq!(compiled.subscription_count, 0);
}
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
        lazy: false,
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
fn policy_groups_resolve_rules_global_and_selection() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec![
            "DOMAIN,example.com,Proxy".into(),
            "DOMAIN,direct.example,OnlyDirect".into(),
            "MATCH,DIRECT".into(),
        ],
        proxy_groups: vec![
            group(
                "Proxy",
                crate::policy_groups::GroupType::Select,
                &["A", "B"],
            ),
            group(
                "OnlyDirect",
                crate::policy_groups::GroupType::Select,
                &["DIRECT"],
            ),
        ],
        group_selections: BTreeMap::from([("Proxy".into(), "B".into())]),
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: Some("a"),
                legacy_server: false,
            },
        )
        .expect("groups compile");
    let proxy = compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("example.com")));
    assert_eq!(proxy, PolicyTarget::Group("Proxy".into()));
    assert_eq!(
        compiled.resolve(&proxy),
        ResolvedTarget::Endpoint("b".into())
    );
    let direct = compiled.decide(
        RoutingMode::Rule,
        &ctx("1.2.3.4", 80, Some("direct.example")),
    );
    assert_eq!(compiled.resolve(&direct), ResolvedTarget::Direct);
    let global = compiled.decide(RoutingMode::Global, &ctx("1.2.3.4", 80, None));
    assert_eq!(
        compiled.resolve(&global),
        ResolvedTarget::Endpoint("a".into())
    );
    assert!(compiled.requires_proxy(RoutingMode::Rule));
    assert!(compiled.requires_proxy(RoutingMode::Global));
}

#[test]
fn policy_group_rejects_cycles_unknown_members_and_bad_selection() {
    let cycle = RoutingConfig {
        proxy_groups: vec![
            group("A", crate::policy_groups::GroupType::Select, &["B"]),
            group("B", crate::policy_groups::GroupType::Select, &["A"]),
        ],
        ..RoutingConfig::default()
    };
    assert!(cycle.compile().is_err());
    let unknown = RoutingConfig {
        proxy_groups: vec![group(
            "A",
            crate::policy_groups::GroupType::Select,
            &["missing"],
        )],
        ..RoutingConfig::default()
    };
    assert!(unknown.compile().is_err());
    let bad_selection = RoutingConfig {
        proxy_groups: vec![group(
            "A",
            crate::policy_groups::GroupType::Select,
            &["DIRECT"],
        )],
        group_selections: BTreeMap::from([("A".into(), "REJECT".into())]),
        ..RoutingConfig::default()
    };
    assert!(bad_selection.compile().is_err());
}

#[test]
fn policy_group_rule_targets_can_be_endpoint_names_and_load_balanced() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["MATCH,LB".into()],
        proxy_groups: vec![group(
            "LB",
            crate::policy_groups::GroupType::LoadBalance,
            &["A", "B"],
        )],
        ..RoutingConfig::default()
    };
    let compiled = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: Some("a"),
                legacy_server: false,
            },
        )
        .expect("load balance compiles");
    let target = compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, None));
    assert_eq!(
        compiled.resolve(&target),
        ResolvedTarget::Endpoint("a".into())
    );
    assert_eq!(
        compiled.resolve(&target),
        ResolvedTarget::Endpoint("b".into())
    );
}

#[test]
fn expanded_mihomo_rule_types_match_metadata() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: Vec::new(),
        group_selections: BTreeMap::new(),
        rules: vec![
            "DOMAIN-REGEX,^.*\\.regex\\.test$,REJECT".into(),
            "DOMAIN-WILDCARD,*.wild.test,REJECT".into(),
            "SRC-IP-CIDR,10.0.0.0/8,REJECT".into(),
            "IP-SUFFIX,1.2.3.4/24,REJECT".into(),
            "IP-SUFFIX,2001:db8::/64,REJECT".into(),
            "DST-PORT,8000-8100,REJECT".into(),
            "SRC-PORT,5000,REJECT".into(),
            "NETWORK,udp,REJECT".into(),
            "AND,((DOMAIN-SUFFIX,logic.test),(DST-PORT,443)),REJECT".into(),
            "OR,((DOMAIN,one.test),(DOMAIN,two.test)),REJECT".into(),
            "MATCH,DIRECT".into(),
        ],
        subscription_rules: Vec::new(),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("compiles");
    let hit = |context: &FlowContext<'_>| {
        compiled.decide(RoutingMode::Rule, context) == PolicyTarget::Reject
    };
    assert!(hit(&ctx("203.0.113.1", 80, Some("a.regex.test"))));
    assert!(hit(&ctx("203.0.113.1", 80, Some("x.wild.test"))));
    assert!(hit(&ctx_with(
        "203.0.113.1",
        80,
        None,
        Some("10.1.2.3"),
        None
    )));
    assert!(hit(&ctx("9.2.3.4", 80, None)));
    assert!(!hit(&ctx("1.2.3.99", 80, None)));
    assert!(hit(&ctx("2001:db8:1:2::", 80, None)));
    assert!(!hit(&ctx("2001:db8:1:2::1", 80, None)));
    assert!(hit(&ctx("203.0.113.1", 8050, None)));
    assert!(hit(&ctx_with("203.0.113.1", 80, None, None, Some(5000))));
    let udp = FlowContext {
        dest: Some("203.0.113.1".parse().expect("ip")),
        port: 80,
        domain: None,
        src: None,
        src_port: None,
        network: "udp",
        inbound: "TUN",
        process: None,
    };
    assert!(hit(&udp));
    assert!(!hit(&ctx("203.0.113.1", 80, Some("logic.test"))));
    assert!(hit(&ctx("203.0.113.1", 443, Some("logic.test"))));
    assert!(hit(&ctx("203.0.113.1", 80, Some("two.test"))));
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("other.test"))
        ),
        PolicyTarget::Direct
    );
    let not = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec![
            "NOT,((DOMAIN,blocked.test)),REJECT".into(),
            "MATCH,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    }
    .compile()
    .expect("not compiles");
    assert_eq!(
        not.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("other.test"))
        ),
        PolicyTarget::Reject
    );
    assert_eq!(
        not.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("blocked.test"))
        ),
        PolicyTarget::Direct
    );
    let inbound = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: Vec::new(),
        group_selections: BTreeMap::new(),
        rules: vec!["IN-TYPE,tun,REJECT".into(), "MATCH,DIRECT".into()],
        subscription_rules: Vec::new(),
        ..RoutingConfig::default()
    }
    .compile()
    .expect("inbound compiles");
    assert_eq!(
        inbound.decide(RoutingMode::Rule, &ctx("203.0.113.1", 80, None)),
        PolicyTarget::Reject
    );
}

#[test]
fn rule_sets_geoip_and_process_rules_compile() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec![
            "RULE-SET,classical,REJECT".into(),
            "RULE-SET,networks,REJECT".into(),
            "RULE-SET,sourced,REJECT,src".into(),
            "RULE-SET,domains,REJECT".into(),
            "GEOIP,cn,REJECT".into(),
            "PROCESS-NAME,UnityHub.exe,PROXY".into(),
            "MATCH,DIRECT".into(),
        ],
        rule_providers: BTreeMap::from([
            (
                "classical".to_owned(),
                RuleProvider {
                    behavior: RuleProviderBehavior::Classical,
                    payload: vec![
                        "DOMAIN-SUFFIX,example.com".into(),
                        "IP-CIDR,198.51.100.0/24,no-resolve".into(),
                        "PROCESS-NAME,com.spotify.music".into(),
                    ],
                },
            ),
            (
                "networks".to_owned(),
                RuleProvider {
                    behavior: RuleProviderBehavior::Ipcidr,
                    payload: vec!["192.0.2.0/24".into()],
                },
            ),
            (
                "sourced".to_owned(),
                RuleProvider {
                    behavior: RuleProviderBehavior::Ipcidr,
                    payload: vec!["10.0.0.0/8".into()],
                },
            ),
            (
                "domains".to_owned(),
                RuleProvider {
                    behavior: RuleProviderBehavior::Domain,
                    payload: vec![
                        "example.org".into(),
                        ".suffix.test".into(),
                        "+.both.test".into(),
                        "*.wild.test".into(),
                    ],
                },
            ),
        ]),
        geoip: BTreeMap::from([("cn".to_owned(), vec!["203.0.113.0/24".into()])]),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("compiles");
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("198.51.100.5", 80, None)),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("198.51.100.5", 80, Some("a.example.com"))
        ),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("example.org"))),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("1.2.3.4", 80, Some("a.suffix.test"))
        ),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("suffix.test"))),
        PolicyTarget::Direct
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("both.test"))),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("x.both.test"))),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("192.0.2.5", 80, None)),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx_with("1.2.3.4", 80, None, Some("10.1.2.3"), None)
        ),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("203.0.113.5", 80, None)),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("a.wild.test"))),
        PolicyTarget::Reject
    );
    let with_process = FlowContext {
        dest: Some("1.2.3.4".parse().expect("ip")),
        port: 80,
        domain: None,
        src: None,
        src_port: None,
        network: "tcp",
        inbound: "TUN",
        process: Some("UnityHub.exe"),
    };
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &with_process),
        PolicyTarget::Proxy
    );
    let spotify = FlowContext {
        dest: Some("1.2.3.4".parse().expect("ip")),
        port: 80,
        domain: None,
        src: None,
        src_port: None,
        network: "tcp",
        inbound: "TUN",
        process: Some("com.spotify.music"),
    };
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &spotify),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, None)),
        PolicyTarget::Direct
    );
}

#[test]
fn missing_rule_provider_or_geoip_is_reported_for_subscriptions() {
    let config = RoutingConfig {
        subscription_rules: vec![
            "RULE-SET,absent,DIRECT".into(),
            "GEOIP,us,DIRECT".into(),
            "MATCH,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("lenient");
    assert_eq!(compiled.subscription_count, 1);
    assert_eq!(compiled.diagnostics.len(), 2);
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("unknown rule-provider"))
    );
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("has no loaded database"))
    );
}

#[test]
fn health_probes_drive_fallback_and_url_test_selection() {
    let url = "https://www.gstatic.com/generate_204";
    let mut fallback = group("FB", crate::policy_groups::GroupType::Fallback, &["A", "B"]);
    fallback.url = Some(url.into());
    fallback.interval = Some(30);
    fallback.timeout = Some(1000);
    let mut url_test = group("UT", crate::policy_groups::GroupType::UrlTest, &["A", "B"]);
    url_test.url = Some(url.into());
    url_test.interval = Some(30);
    url_test.timeout = Some(1000);
    url_test.tolerance = Some(50);
    let mut second = group("UT2", crate::policy_groups::GroupType::UrlTest, &["A", "B"]);
    second.url = Some("https://example.test/204".into());
    second.interval = Some(30);
    second.timeout = Some(1000);
    let config = RoutingConfig {
        proxy_groups: vec![fallback, url_test, second],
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
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("a".into())
    );
    health.record("a", url, false, 5000);
    health.record("b", url, true, 42);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("b".into())
    );
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("b".into())
    );
    health.record("a", url, true, 10);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("b".into()),
        "b is the runtime current member and a is within tolerance"
    );
    health.record("b", url, true, 100);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("a".into())
    );
    health.record("a", url, true, 50);
    health.record("b", url, true, 40);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("a".into()),
        "a is current and b is within tolerance"
    );
    health.record("a", url, true, 100);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT".into())),
        ResolvedTarget::Endpoint("b".into())
    );
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("FB".into())),
        ResolvedTarget::Endpoint("a".into())
    );
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT2".into())),
        ResolvedTarget::Endpoint("a".into()),
        "health from another test URL must not leak into UT2"
    );
    health.record("a", "https://example.test/204", false, 5000);
    health.record("b", "https://example.test/204", true, 12);
    assert_eq!(
        compiled.resolve(&PolicyTarget::Group("UT2".into())),
        ResolvedTarget::Endpoint("b".into())
    );
    let targets = compiled.groups.probe_targets();
    assert!(
        targets
            .iter()
            .any(|target| { target.endpoint_id == "a" && target.url.contains("gstatic.com") })
    );
    assert_eq!(compiled.groups.probe_interval_secs(), 30);
}

#[test]
fn provider_bad_lines_become_diagnostics() {
    let long_line = format!("DOMAIN,{}", "a".repeat(600));
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["RULE-SET,mixed,REJECT".into(), "MATCH,DIRECT".into()],
        rule_providers: BTreeMap::from([(
            "mixed".to_owned(),
            RuleProvider {
                behavior: RuleProviderBehavior::Classical,
                payload: vec![
                    "DOMAIN,ok.test".into(),
                    "GEOSITE,cn".into(),
                    long_line,
                    "DOMAIN-SUFFIX,good.test".into(),
                ],
            },
        )]),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("provider errors are diagnostics");
    assert_eq!(compiled.diagnostics.len(), 2);
    assert!(
        compiled
            .diagnostics
            .iter()
            .all(|item| item.source == "provider:mixed")
    );
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("unsupported rule type"))
    );
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("exceeds"))
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("ok.test"))),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("a.good.test"))),
        PolicyTarget::Reject
    );
}

#[test]
fn geoip_adjacent_ranges_merge_before_limit() {
    let cidrs: Vec<String> = (0..=524_288)
        .map(|index| {
            format!(
                "{}.{}.{}.0/24",
                10 + index / 65_536,
                (index / 256) % 256,
                index % 256
            )
        })
        .collect();
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["GEOIP,big,REJECT".into(), "MATCH,DIRECT".into()],
        geoip: BTreeMap::from([("big".to_owned(), cidrs)]),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("merged geoip compiles");
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("18.0.0.5", 80, None)),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("18.0.1.5", 80, None)),
        PolicyTarget::Direct
    );
}

#[test]
fn duplicate_normalized_geoip_keys_are_rejected() {
    let config = RoutingConfig {
        geoip: BTreeMap::from([
            ("CN".to_owned(), vec!["203.0.113.0/24".to_owned()]),
            ("cn".to_owned(), vec!["198.51.100.0/24".to_owned()]),
        ]),
        ..RoutingConfig::default()
    };
    let error = config.compile().expect_err("duplicate geoip keys");
    assert!(format!("{error}").contains("duplicated"), "{error}");
}

#[test]
fn proxy_group_rejects_whitespace_and_unsupported_load_balance_strategy() {
    let mut spaced = group(" Spaced", crate::policy_groups::GroupType::Select, &["A"]);
    spaced.name = " Spaced".into();
    let config = RoutingConfig {
        proxy_groups: vec![spaced],
        ..RoutingConfig::default()
    };
    let error = config.compile().expect_err("whitespace group name");
    assert!(format!("{error}").contains("whitespace"), "{error}");

    let mut load = group(
        "LB",
        crate::policy_groups::GroupType::LoadBalance,
        &["A", "B"],
    );
    load.strategy = Some("consistent-hashing".into());
    let config = RoutingConfig {
        proxy_groups: vec![load],
        ..RoutingConfig::default()
    };
    let error = config
        .compile_with_context(
            MAX_RULES,
            PolicyContext {
                endpoints: &endpoints(),
                selected_endpoint: Some("a"),
                legacy_server: false,
            },
        )
        .expect_err("unsupported strategy");
    assert!(
        format!("{error}").contains("unsupported load-balance strategy"),
        "{error}"
    );
}

#[test]
fn domain_regex_keeps_commas_and_parentheses() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec![
            "DOMAIN-REGEX,^ad[0-9]{1,3},(foo|bar)\\.example\\.com$,REJECT".into(),
            "RULE-SET,regex,REJECT".into(),
            "MATCH,DIRECT".into(),
        ],
        rule_providers: BTreeMap::from([(
            "regex".to_owned(),
            RuleProvider {
                behavior: RuleProviderBehavior::Classical,
                payload: vec!["DOMAIN-REGEX,^track[0-9],(one|two)\\.provider\\.test$".into()],
            },
        )]),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("regex compiles");
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("ad12,foo.example.com"))
        ),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("ad12,other.example.com"))
        ),
        PolicyTarget::Direct
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx("203.0.113.1", 80, Some("track1,one.provider.test"))
        ),
        PolicyTarget::Reject
    );
}

#[test]
fn logic_depth_is_bounded_and_regex_subrules_keep_parens() {
    let nested = |depth: usize| {
        let mut payload = "((DOMAIN,a.test))".to_owned();
        for _ in 1..depth {
            payload = format!("((NOT,{payload}))");
        }
        format!("NOT,{payload},DIRECT")
    };
    let allowed = RoutingConfig {
        rules: vec![nested(16)],
        ..RoutingConfig::default()
    };
    assert!(allowed.compile().is_ok());
    let too_deep = RoutingConfig {
        rules: vec![nested(17)],
        ..RoutingConfig::default()
    };
    let error = too_deep.compile().expect_err("depth limit");
    assert!(format!("{error}").contains("nesting"), "{error}");

    let config = RoutingConfig {
        rules: vec![
            "AND,((DOMAIN-REGEX,^foo\\(bar$),(DST-PORT,443)),REJECT".into(),
            "AND,((DOMAIN-REGEX,^a[()]b$),(DST-PORT,80)),REJECT".into(),
            "MATCH,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("regex subrules compile");
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 443, Some("foo(bar"))),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("a)b"))),
        PolicyTarget::Reject
    );
}

#[test]
fn domain_regex_rejects_missing_or_extra_target_fields() {
    for line in ["DOMAIN-REGEX,^foo,bar$", "DOMAIN-REGEX,^foo$,DIRECT,extra"] {
        let config = RoutingConfig {
            rules: vec![line.into()],
            ..RoutingConfig::default()
        };
        assert!(config.compile().is_err(), "{line}");
    }
}
