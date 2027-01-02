use super::*;

fn ctx<'a>(ip: &str, port: u16, domain: Option<&'a str>) -> FlowContext<'a> {
    FlowContext {
        dest: Some(ip.parse().expect("ip")),
        port,
        domain,
        sniff_host: None,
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
        sniff_host: None,
        src: src.map(|value| value.parse().expect("src")),
        src_port,
        network: "tcp",
        inbound: "TUN",
        process: None,
    }
}

#[test]
fn source_rule_set_ignores_destination_domain() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["RULE-SET,domains,REJECT,src".into(), "MATCH,DIRECT".into()],
        rule_providers: BTreeMap::from([(
            "domains".to_owned(),
            RuleProvider {
                behavior: RuleProviderBehavior::Domain,
                payload: vec!["blocked.test".into()],
            },
        )]),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("source rule set compiles");
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx_with(
                "1.2.3.4",
                80,
                Some("blocked.test"),
                Some("10.0.0.1"),
                Some(1234)
            )
        ),
        PolicyTarget::Direct
    );
}

#[test]
fn source_rule_set_source_matchers_see_the_source_address() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["RULE-SET,sourced,REJECT,src".into(), "MATCH,DIRECT".into()],
        rule_providers: BTreeMap::from([(
            "sourced".to_owned(),
            RuleProvider {
                behavior: RuleProviderBehavior::Classical,
                payload: vec!["SRC-IP-CIDR,10.0.0.0/8".into()],
            },
        )]),
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("source rule set compiles");
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx_with("1.2.3.4", 80, None, Some("10.0.0.1"), Some(1234))
        ),
        PolicyTarget::Reject
    );
    assert_eq!(
        compiled.decide(
            RoutingMode::Rule,
            &ctx_with("10.0.0.1", 80, None, Some("1.2.3.4"), Some(1234))
        ),
        PolicyTarget::Direct
    );
}

#[test]
fn lenient_domain_regex_maps_unknown_target_with_spaces() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        subscription_rules: vec![
            "DOMAIN-REGEX,^example\\.com$,\u{1f1ed}\u{1f1f0} Hong Kong 01".into(),
            "MATCH,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("lenient rule compiles");
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("mapped to PROXY")),
        "{:?}",
        compiled.diagnostics
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("example.com"))),
        PolicyTarget::Proxy
    );
}

#[test]
fn domain_regex_comma_in_pattern_keeps_target() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["DOMAIN-REGEX,^a,DIRECT,b$,REJECT".into()],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("regex with comma compiles");
    assert_eq!(compiled.rules[0].target, PolicyTarget::Reject);
}

#[test]
fn strict_matcher_rejects_trailing_parameters() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["DOMAIN,example.com,DIRECT,no-resolve".into()],
        ..RoutingConfig::default()
    };
    let error = config
        .compile()
        .expect_err("trailing parameter must be rejected");
    assert!(
        format!("{error}").contains("takes no extra parameters"),
        "{error}"
    );
}

#[test]
fn empty_domain_regex_is_rejected_in_logic_and_providers() {
    let logic = RoutingConfig {
        rules: vec!["AND,((DOMAIN-REGEX,),(DST-PORT,443)),REJECT".into()],
        ..RoutingConfig::default()
    };
    let error = logic.compile().expect_err("empty logic regex");
    assert!(
        format!("{error}").contains("DOMAIN-REGEX payload is empty"),
        "{error}"
    );
    let provider = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["RULE-SET,empty,REJECT".into(), "MATCH,DIRECT".into()],
        rule_providers: BTreeMap::from([(
            "empty".to_owned(),
            RuleProvider {
                behavior: RuleProviderBehavior::Classical,
                payload: vec!["DOMAIN-REGEX,".into()],
            },
        )]),
        ..RoutingConfig::default()
    };
    let compiled = provider
        .compile()
        .expect("provider error becomes diagnostic");
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("DOMAIN-REGEX payload is empty")),
        "{:?}",
        compiled.diagnostics
    );
}

#[test]
fn nested_logic_domain_regex_handles_escaped_parentheses() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec![
            "AND,((AND,((DOMAIN-REGEX,^foo\\(bar$),(DST-PORT,443))),(DST-PORT,443)),REJECT".into(),
            "MATCH,DIRECT".into(),
        ],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("nested regex compiles");
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 443, Some("foo(bar"))),
        PolicyTarget::Reject
    );
}

#[test]
fn strict_logic_rules_reject_trailing_parameters() {
    let top = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["AND,((DOMAIN,example.com)),REJECT,no-resolve".into()],
        ..RoutingConfig::default()
    };
    let error = top.compile().expect_err("top-level logic params");
    assert!(
        format!("{error}").contains("AND takes no extra parameters"),
        "{error}"
    );
    let nested = RoutingConfig {
        mode: RoutingMode::Rule,
        rules: vec!["AND,((AND,((DOMAIN,example.com)),no-resolve)),REJECT".into()],
        ..RoutingConfig::default()
    };
    let error = nested.compile().expect_err("nested logic params");
    assert!(
        format!("{error}").contains("AND takes no extra parameters"),
        "{error}"
    );
}

#[test]
fn lenient_domain_regex_missing_target_is_a_diagnostic() {
    let config = RoutingConfig {
        mode: RoutingMode::Rule,
        subscription_rules: vec!["DOMAIN-REGEX,^foo,bar$".into(), "MATCH,DIRECT".into()],
        ..RoutingConfig::default()
    };
    let compiled = config.compile().expect("lenient compile");
    assert!(
        compiled
            .diagnostics
            .iter()
            .any(|item| item.reason.contains("invalid or missing target")),
        "{:?}",
        compiled.diagnostics
    );
    assert_eq!(
        compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("foo"))),
        PolicyTarget::Direct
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
