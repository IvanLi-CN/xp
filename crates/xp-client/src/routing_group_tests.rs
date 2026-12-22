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
        lazy: false,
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
    compiled
        .groups
        .health()
        .record("b", "https://example.test/204", true, 12);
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
