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
