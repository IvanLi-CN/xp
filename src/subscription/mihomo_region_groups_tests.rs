use super::test_fixtures::*;
use super::*;

use pretty_assertions::assert_eq;
use serde_yaml::Value;
use xp_test_fixtures::{
    endpoint_server_psk_b64, label_tokyo_a as fixture_label_tokyo_a,
    label_tokyo_b as fixture_label_tokyo_b, subscription_host_example as fixture_host_example,
    subscription_host_hkl as fixture_host_hkl, subscription_node_n1 as fixture_node_n1,
    subscription_node_n2 as fixture_node_n2,
};

fn sample_topology() -> (
    User,
    Vec<Node>,
    Vec<Endpoint>,
    Vec<NodeUserEndpointMembership>,
    std::collections::BTreeMap<String, NodeEgressProbeState>,
) {
    let u = user("alice");
    let nodes = vec![
        node(
            fixture_node_n1(),
            fixture_label_tokyo_a,
            fixture_host_example(),
        ),
        node(fixture_node_n2(), fixture_label_tokyo_b, fixture_host_hkl()),
    ];
    let endpoints = vec![
        endpoint_ss("e1", "n1", "ss", 443, endpoint_server_psk_b64()),
        endpoint_vless("e2", "n1", "vless", 8443, VlessFixtureMode::Standard),
        endpoint_vless("e4", "n2", "vless", 9443, VlessFixtureMode::Standard),
    ];
    let memberships = vec![
        membership("n1", "e1"),
        membership("n1", "e2"),
        membership("n2", "e4"),
    ];
    let probes = probe_map(&[
        ("n1", NodeSubscriptionRegion::Japan),
        ("n2", NodeSubscriptionRegion::Singapore),
    ]);
    (u, nodes, endpoints, memberships, probes)
}

fn find_group<'a>(root: &'a Value, name: &str) -> &'a Value {
    root.get("proxy-groups")
        .and_then(Value::as_sequence)
        .and_then(|groups| {
            groups
                .iter()
                .find(|group| group.get("name").and_then(Value::as_str) == Some(name))
        })
        .unwrap_or_else(|| panic!("group {name} must exist"))
}

fn group_proxy_names(root: &Value, name: &str) -> Vec<String> {
    find_group(root, name)
        .get("proxies")
        .and_then(Value::as_sequence)
        .map(|seq| {
            seq.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn all_group_names(root: &Value) -> Vec<String> {
    root.get("proxy-groups")
        .and_then(Value::as_sequence)
        .expect("proxy-groups must exist")
        .iter()
        .filter_map(|group| group.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn has_any_region_group(root: &Value) -> bool {
    all_group_names(root).iter().any(|name| {
        MIHOMO_REGION_GROUP_NAMES.contains(&name.as_str())
            || MIHOMO_LEGACY_REGION_GROUP_NAMES.contains(&name.as_str())
    })
}

fn has_any_region_ref(names: &[String]) -> bool {
    names.iter().any(|name| {
        MIHOMO_REGION_GROUP_NAMES.contains(&name.as_str())
            || MIHOMO_LEGACY_REGION_GROUP_NAMES.contains(&name.as_str())
    })
}

#[test]
fn x_xp_default_omitted_empty_and_true_render_identically_and_strip_directive() {
    let (u, nodes, endpoints, memberships, probes) = sample_topology();
    let base_mixin = r#"port: 0
proxy-groups:
  - name: "🎯 全球直连"
    type: select
    proxies: ["DIRECT"]
  - name: "🎵 Spotify"
    type: select
    proxies:
      - "💎 节点选择"
      - "🌟 <region>"
      - "🛬 <node>"
      - "🎯 全球直连"
rules:
  - MATCH,💎 节点选择
"#;
    let variants = [
        base_mixin.to_string(),
        format!("x-xp: {{}}\n{base_mixin}"),
        format!("x-xp:\n  region-groups: true\n{base_mixin}"),
    ];

    let mut provider_outputs = Vec::new();
    let mut direct_outputs = Vec::new();
    for mixin_yaml in variants {
        let profile = UserMihomoProfile {
            mixin_yaml,
            extra_proxies_yaml: String::new(),
            extra_proxy_providers_yaml: String::new(),
        };
        let provider_yaml = build_mihomo_provider_yaml_with_node_probes(
            SEED,
            &u,
            &memberships,
            &endpoints,
            &nodes,
            &probes,
            &profile,
            xp_test_fixtures::subscription_provider_system_url(),
        )
        .expect("default provider render must succeed");
        let direct_yaml = build_mihomo_yaml_with_node_probes(
            SEED,
            &u,
            &memberships,
            &endpoints,
            &nodes,
            &probes,
            &profile,
        )
        .expect("default direct render must succeed");
        let provider_root: Value = serde_yaml::from_str(&provider_yaml).unwrap();
        let direct_root: Value = serde_yaml::from_str(&direct_yaml).unwrap();
        assert!(provider_root.get("x-xp").is_none());
        assert!(direct_root.get("x-xp").is_none());
        provider_outputs.push(provider_yaml);
        direct_outputs.push(direct_yaml);
    }

    assert_eq!(provider_outputs[1], provider_outputs[0]);
    assert_eq!(provider_outputs[2], provider_outputs[0]);
    assert_eq!(direct_outputs[1], direct_outputs[0]);
    assert_eq!(direct_outputs[2], direct_outputs[0]);
}

#[test]
fn x_xp_region_groups_false_omits_region_groups_and_preserves_landing_and_custom_groups() {
    let (u, nodes, endpoints, memberships, probes) = sample_topology();
    let profile = UserMihomoProfile {
        mixin_yaml: r#"x-xp:
  region-groups: false
port: 0
proxy-groups:
  - name: "🔒 高质量"
    type: select
    use: ["providerA"]
    exclude-filter: "(?:-chain|-ss)$"
  - name: "🤖 AI"
    type: select
    proxies:
      - "💎 节点选择"
      - "DIRECT"
  - name: "🎵 Spotify"
    type: select
    proxies:
      - "💎 节点选择"
      - "🌟 <region>"
      - "🛬 <node>"
      - "DIRECT"
  - name: "RegionOnly"
    type: select
    proxies:
      - "🌟 <region>"
  - name: "🔒 Japan"
    type: select
    proxies: ["DIRECT"]
rules:
  - MATCH,💎 节点选择
"#
        .to_string(),
        extra_proxies_yaml: String::new(),
        extra_proxy_providers_yaml: r#"providerA:
  type: http
  path: ./provider-a.yaml
  url: https://example.com/a
"#
        .to_string(),
    };

    let provider_yaml = build_mihomo_provider_yaml_with_node_probes(
        SEED,
        &u,
        &memberships,
        &endpoints,
        &nodes,
        &probes,
        &profile,
        xp_test_fixtures::subscription_provider_system_url(),
    )
    .expect("provider opt-out render must succeed");
    let direct_yaml = build_mihomo_yaml_with_node_probes(
        SEED,
        &u,
        &memberships,
        &endpoints,
        &nodes,
        &probes,
        &profile,
    )
    .expect("direct opt-out render must succeed");

    for (label, yaml, is_provider) in [
        ("provider", provider_yaml, true),
        ("direct", direct_yaml, false),
    ] {
        let root: Value = serde_yaml::from_str(&yaml).unwrap();
        assert!(root.get("x-xp").is_none(), "{label} must strip x-xp");
        assert!(
            !has_any_region_group(&root),
            "{label} must omit all managed region groups"
        );

        let names = all_group_names(&root);
        assert!(names.contains(&"🤖 AI".to_string()));
        assert!(names.contains(&"🎵 Spotify".to_string()));
        assert!(names.contains(&"🔒 落地".to_string()));
        assert!(names.contains(&"🤯 落地".to_string()));
        assert!(names.contains(&"💎 高质量".to_string()));
        assert!(names.contains(&"💎 节点选择".to_string()));
        assert!(names.contains(&"🛬 Tokyo-A".to_string()));
        assert!(names.contains(&"🛬 Tokyo-B".to_string()));
        assert!(names.iter().any(|name| name.starts_with("🛣️ ")));

        let hq = find_group(&root, "🔒 高质量");
        let hq_proxies = group_proxy_names(&root, "🔒 高质量");
        assert!(!has_any_region_ref(&hq_proxies));
        assert!(hq_proxies.contains(&"🛬 Tokyo-A".to_string()));
        assert!(hq_proxies.contains(&"🛬 Tokyo-B".to_string()));
        let hq_exclude = hq
            .get("exclude-filter")
            .and_then(Value::as_str)
            .expect("exclude-filter must be preserved");
        assert!(hq_exclude.contains("(?:-chain|-ss)$"));
        let hq_use = hq
            .get("use")
            .and_then(Value::as_sequence)
            .expect("use must be preserved");
        assert!(hq_use.iter().any(|v| v.as_str() == Some("providerA")));
        if is_provider {
            assert!(
                hq_use
                    .iter()
                    .any(|v| v.as_str() == Some(MIHOMO_SYSTEM_PROVIDER_NAME))
            );
            let hq_filter = hq.get("filter").and_then(Value::as_str).unwrap();
            assert!(hq_filter.contains(r"Tokyo\-A\-reality"));
            assert!(hq_filter.contains(r"Tokyo\-B\-reality"));
            assert!(hq_exclude.contains(r"Tokyo\-A\-ss"));
        } else {
            assert!(hq_proxies.contains(&"Tokyo-A-reality".to_string()));
            assert!(hq_proxies.contains(&"Tokyo-B-reality".to_string()));
        }

        let selector = find_group(&root, "🚀 节点选择");
        let selector_proxies = group_proxy_names(&root, "🚀 节点选择");
        assert!(!has_any_region_ref(&selector_proxies));
        if is_provider {
            assert_eq!(
                selector_proxies,
                vec!["🛬 Tokyo-A", "🛬 Tokyo-B", "💎 高质量"]
            );
            assert!(selector.get("use").is_some());
            let filter = selector.get("filter").and_then(Value::as_str).unwrap();
            assert!(filter.contains(r"Tokyo\-A\-reality"));
            assert!(filter.contains(r"Tokyo\-B\-reality"));
        } else {
            assert_eq!(
                selector_proxies,
                vec![
                    "🛬 Tokyo-A",
                    "🛬 Tokyo-B",
                    "Tokyo-A-reality",
                    "Tokyo-B-reality",
                    "💎 高质量",
                ]
            );
        }

        let all_proxies = group_proxy_names(&root, "🤯 All");
        assert!(!has_any_region_ref(&all_proxies));
        assert_eq!(all_proxies, vec!["🛬 Tokyo-A", "🛬 Tokyo-B"]);

        assert_eq!(
            group_proxy_names(&root, "🎵 Spotify"),
            vec!["💎 节点选择", "🛬 Tokyo-A", "🛬 Tokyo-B", "DIRECT"]
        );
        assert_eq!(group_proxy_names(&root, "RegionOnly"), vec!["DIRECT"]);
    }
}

#[test]
fn x_xp_region_groups_false_with_zero_nodes_keeps_config_valid_and_fail_closed() {
    let profile = UserMihomoProfile {
        mixin_yaml: r#"x-xp:
  region-groups: false
port: 0
proxy-groups:
  - name: "🔒 高质量"
    type: select
    proxies: ["stale-proxy"]
  - name: "🎵 Spotify"
    type: select
    proxies:
      - "💎 节点选择"
      - "🌟 <region>"
      - "🛬 <node>"
      - "DIRECT"
rules:
  - MATCH,💎 节点选择
"#
        .to_string(),
        extra_proxies_yaml: String::new(),
        extra_proxy_providers_yaml: String::new(),
    };

    validate_mihomo_profile_via_provider_render(
        SEED,
        &user("alice"),
        &[],
        &[],
        &[],
        &std::collections::BTreeMap::new(),
        &profile,
        xp_test_fixtures::subscription_provider_system_url(),
    )
    .expect("zero-node opt-out profile must validate");

    let provider_yaml = build_mihomo_provider_yaml_with_node_probes(
        SEED,
        &user("alice"),
        &[],
        &[],
        &[],
        &std::collections::BTreeMap::new(),
        &profile,
        xp_test_fixtures::subscription_provider_system_url(),
    )
    .expect("zero-node provider render must succeed");
    let provider_root: Value = serde_yaml::from_str(&provider_yaml).unwrap();
    assert!(provider_root.get("x-xp").is_none());
    assert!(!has_any_region_group(&provider_root));
    assert_eq!(group_proxy_names(&provider_root, "🤯 All"), vec!["DIRECT"]);
    assert_eq!(
        group_proxy_names(&provider_root, "🚀 节点选择"),
        vec!["💎 高质量"]
    );
    let provider_hq = find_group(&provider_root, "🔒 高质量");
    assert!(provider_hq.get("proxies").is_none());
    assert_eq!(
        provider_hq.get("empty-fallback").and_then(Value::as_str),
        Some(MIHOMO_FAIL_CLOSED_FALLBACK)
    );

    let direct_yaml = build_mihomo_yaml_with_node_probes(
        SEED,
        &user("alice"),
        &[],
        &[],
        &[],
        &std::collections::BTreeMap::new(),
        &profile,
    )
    .expect("zero-node direct render must succeed");
    let direct_root: Value = serde_yaml::from_str(&direct_yaml).unwrap();
    assert!(direct_root.get("x-xp").is_none());
    assert!(!has_any_region_group(&direct_root));
    assert_eq!(group_proxy_names(&direct_root, "🤯 All"), vec!["DIRECT"]);
    assert_eq!(group_proxy_names(&direct_root, "🔒 高质量"), vec!["DIRECT"]);
    assert_eq!(
        group_proxy_names(&direct_root, "🚀 节点选择"),
        vec!["💎 高质量"]
    );
}

#[test]
fn x_xp_region_groups_false_rejects_residual_region_references() {
    let (u, nodes, endpoints, memberships, probes) = sample_topology();
    let cases = [
        (
            r#"x-xp:
  region-groups: false
proxy-groups:
  - name: "Custom"
    type: select
    proxies: ["🌟 Japan"]
rules: []
"#,
            "",
            "🌟 Japan",
        ),
        (
            r#"x-xp:
  region-groups: false
proxy-groups:
  - name: "Custom"
    type: select
    proxies: ["🔒 US"]
rules: []
"#,
            "",
            "🔒 US",
        ),
        (
            r#"x-xp:
  region-groups: false
proxy-groups:
  - name: "Custom"
    type: select
    proxies: ["🤯 Japan"]
rules: []
"#,
            "",
            "🤯 Japan",
        ),
        (
            r#"x-xp:
  region-groups: false
rules:
  - MATCH,🌟 Japan
"#,
            "",
            "🌟 Japan",
        ),
        (
            r#"x-xp:
  region-groups: false
rules:
  - MATCH,🔒 US
"#,
            "",
            "🔒 US",
        ),
        (
            "x-xp:\n  region-groups: false\nrules: []\n",
            concat!(
                "- name: custom-dialer-jp\n",
                "  type: ss\n",
                "  server: custom.example.com\n",
                "  port: 443\n",
                "  cipher: 2022-blake3-aes-128-gcm\n",
                "  password: \"abc:def\"\n",
                "  udp: true\n",
                "  dialer-proxy: 🌟 Japan\n",
            ),
            "🌟 Japan",
        ),
        (
            "x-xp:\n  region-groups: false\nrules: []\n",
            concat!(
                "- name: custom-dialer-us\n",
                "  type: ss\n",
                "  server: custom.example.com\n",
                "  port: 443\n",
                "  cipher: 2022-blake3-aes-128-gcm\n",
                "  password: \"abc:def\"\n",
                "  udp: true\n",
                "  dialer-proxy: 🔒 US\n",
            ),
            "🔒 US",
        ),
    ];

    for (mixin_yaml, extra_proxies_yaml, expected_target) in cases {
        let profile = UserMihomoProfile {
            mixin_yaml: mixin_yaml.to_string(),
            extra_proxies_yaml: extra_proxies_yaml.to_string(),
            extra_proxy_providers_yaml: String::new(),
        };
        let err = build_mihomo_provider_yaml_with_node_probes(
            SEED,
            &u,
            &memberships,
            &endpoints,
            &nodes,
            &probes,
            &profile,
            xp_test_fixtures::subscription_provider_system_url(),
        )
        .expect_err("residual region reference must fail");
        assert!(
            matches!(
                err,
                SubscriptionError::MihomoInvalidFinalConfigReference { ref target, .. }
                    if target == expected_target
            ),
            "expected invalid ref for {expected_target}, got {err:?}"
        );
    }
}

#[test]
fn x_xp_invalid_schema_is_rejected_on_both_routes() {
    let invalid_mixins = [
        "x-xp: null\nport: 0\n",
        "x-xp: false\nport: 0\n",
        "x-xp: []\nport: 0\n",
        "x-xp: \"off\"\nport: 0\n",
        "x-xp:\n  123: false\nport: 0\n",
        "x-xp:\n  region_groups: false\nport: 0\n",
        "x-xp:\n  unknown: true\nport: 0\n",
        "x-xp:\n  region-groups: \"false\"\nport: 0\n",
        "x-xp:\n  region-groups: 0\nport: 0\n",
        "x-xp:\n  region-groups: null\nport: 0\n",
    ];

    for mixin_yaml in invalid_mixins {
        let profile = UserMihomoProfile {
            mixin_yaml: mixin_yaml.to_string(),
            extra_proxies_yaml: String::new(),
            extra_proxy_providers_yaml: String::new(),
        };
        let provider_err = build_mihomo_provider_yaml_with_node_probes(
            SEED,
            &user("alice"),
            &[],
            &[],
            &[],
            &std::collections::BTreeMap::new(),
            &profile,
            xp_test_fixtures::subscription_provider_system_url(),
        )
        .expect_err("invalid x-xp must fail on provider route");
        assert!(
            matches!(
                provider_err,
                SubscriptionError::MihomoInvalidXpOptions { .. }
            ),
            "unexpected provider error for {mixin_yaml:?}: {provider_err:?}"
        );

        let direct_err = build_mihomo_yaml_with_node_probes(
            SEED,
            &user("alice"),
            &[],
            &[],
            &[],
            &std::collections::BTreeMap::new(),
            &profile,
        )
        .expect_err("invalid x-xp must fail on direct route");
        assert!(
            matches!(direct_err, SubscriptionError::MihomoInvalidXpOptions { .. }),
            "unexpected direct error for {mixin_yaml:?}: {direct_err:?}"
        );
    }
}
