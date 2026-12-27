use super::*;
use pretty_assertions::assert_eq;

const REGION_GROUP_NAMES: [&str; 21] = [
    "🌟 Japan",
    "🔒 Japan",
    "🤯 Japan",
    "🌟 HongKong",
    "🔒 HongKong",
    "🤯 HongKong",
    "🌟 Taiwan",
    "🔒 Taiwan",
    "🤯 Taiwan",
    "🌟 Korea",
    "🔒 Korea",
    "🤯 Korea",
    "🌟 Singapore",
    "🔒 Singapore",
    "🤯 Singapore",
    "🌟 US",
    "🔒 US",
    "🤯 US",
    "🌟 Other",
    "🔒 Other",
    "🤯 Other",
];

fn group_proxy_names(yaml: &YamlValue, name: &str) -> Vec<String> {
    yaml.get("proxy-groups")
        .and_then(YamlValue::as_sequence)
        .and_then(|groups| {
            groups
                .iter()
                .find(|group| group.get("name").and_then(YamlValue::as_str) == Some(name))
        })
        .and_then(|group| group.get("proxies"))
        .and_then(YamlValue::as_sequence)
        .map(|seq| {
            seq.iter()
                .filter_map(YamlValue::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn admin_user_mihomo_profile_x_xp_region_groups_false_roundtrip_and_render() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token.clone();
    let mixin = r#"x-xp:
  region-groups: false
port: 0
proxy-groups:
  - name: "🔒 高质量"
    type: select
    exclude-filter: "(?:-chain|-ss)$"
  - name: "Custom"
    type: select
    proxies:
      - "💎 节点选择"
      - "🌟 <region>"
      - "DIRECT"
rules:
  - MATCH,💎 节点选择
"#;

    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
                "mixin_yaml": mixin,
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    let get_res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
        ))
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    let stored = body_json(get_res).await;
    assert_eq!(stored["mixin_yaml"].as_str(), Some(mixin));

    let sub_res = app
        .oneshot(req("GET", &format!("/api/sub/{token}?format=mihomo")))
        .await
        .unwrap();
    assert_eq!(sub_res.status(), StatusCode::OK);
    let yaml: YamlValue = serde_yaml::from_str(&body_text(sub_res).await).unwrap();

    assert!(yaml.get("x-xp").is_none(), "rendered yaml must strip x-xp");
    let groups = yaml
        .get("proxy-groups")
        .and_then(YamlValue::as_sequence)
        .expect("proxy-groups must exist");
    let group_names = groups
        .iter()
        .filter_map(|group| group.get("name").and_then(YamlValue::as_str))
        .collect::<Vec<_>>();
    assert!(
        !group_names
            .iter()
            .any(|name| REGION_GROUP_NAMES.contains(name)),
        "region groups must be omitted: {group_names:?}"
    );
    assert!(group_names.contains(&"Custom"));
    let landing_names = group_names
        .iter()
        .copied()
        .filter(|name| name.starts_with("🛬 "))
        .collect::<Vec<_>>();
    assert!(!landing_names.is_empty());

    for aggregate in ["🔒 高质量", "🚀 节点选择", "🤯 All"] {
        let refs = group_proxy_names(&yaml, aggregate);
        assert!(
            !refs
                .iter()
                .any(|r| REGION_GROUP_NAMES.contains(&r.as_str())),
            "{aggregate} must not reference region groups: {refs:?}"
        );
        for landing in &landing_names {
            assert!(
                refs.contains(&(*landing).to_string()),
                "{aggregate} must retain {landing}: {refs:?}"
            );
        }
    }

    let hq = groups
        .iter()
        .find(|g| g.get("name").and_then(YamlValue::as_str) == Some("🔒 高质量"))
        .expect("high quality group must exist");
    let exclude = hq
        .get("exclude-filter")
        .and_then(YamlValue::as_str)
        .expect("exclude-filter must be preserved");
    assert!(exclude.contains("(?:-chain|-ss)$"));
    assert_eq!(
        group_proxy_names(&yaml, "Custom"),
        vec!["💎 节点选择", "DIRECT"]
    );
}

#[tokio::test]
async fn admin_user_mihomo_profile_put_rejects_invalid_x_xp_and_residual_region_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id;

    let cases = [
        "x-xp: false\nport: 0\n",
        "x-xp:\n  unknown: true\nport: 0\n",
        "x-xp:\n  region-groups: \"false\"\nport: 0\n",
        concat!(
            "x-xp:\n",
            "  region-groups: false\n",
            "proxy-groups:\n",
            "  - name: \"C\"\n",
            "    type: select\n",
            "    proxies: [\"🌟 Japan\"]\n",
            "rules: []\n",
        ),
        "x-xp:\n  region-groups: false\nrules:\n  - MATCH,🔒 US\n",
    ];
    for mixin_yaml in cases {
        let res = app
            .clone()
            .oneshot(req_authed_json(
                "PUT",
                &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
                json!({
                    "mixin_yaml": mixin_yaml,
                    "extra_proxies_yaml": "",
                    "extra_proxy_providers_yaml": "",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "mixin={mixin_yaml}");
        let body = body_json(res).await;
        assert_eq!(body["error"]["code"], "invalid_request");
    }
}

#[tokio::test]
async fn subscription_render_returns_400_for_stored_invalid_x_xp() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    {
        let mut guard = store.lock().await;
        guard.state_mut().user_mihomo_profiles.insert(
            fixtures.user_id.clone(),
            crate::state::UserMihomoProfile {
                mixin_yaml: "x-xp:\n  unknown: true\nport: 0\n".to_string(),
                extra_proxies_yaml: String::new(),
                extra_proxy_providers_yaml: String::new(),
            },
        );
    }

    let res = app
        .oneshot(req(
            "GET",
            &format!("/api/sub/{}?format=mihomo", fixtures.subscription_token),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_json(res).await;
    assert_eq!(body["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn provider_and_mirror_routes_honor_x_xp_region_groups_false() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixtures = setup_subscription_fixtures(&tmp, &app).await;
    let user_id = fixtures.user_id.clone();
    let token = fixtures.subscription_token.clone();
    let mixin = r#"x-xp:
  region-groups: false
port: 0
rule-providers:
  ads:
    type: http
    behavior: domain
    url: https://rules.example/ads.yaml
rules:
  - MATCH,💎 节点选择
"#;

    let put_res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/subscription-mihomo-profile"),
            json!({
                "mixin_yaml": mixin,
                "extra_proxies_yaml": "",
                "extra_proxy_providers_yaml": "",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);

    for (uri, expect_mirror) in [
        (format!("/api/sub/{token}/mihomo/provider"), false),
        (
            format!("/api/sub/{token}?format=mihomo&external_resources=mirror"),
            true,
        ),
    ] {
        let res = app.clone().oneshot(req("GET", &uri)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "uri={uri}");
        let yaml: YamlValue = serde_yaml::from_str(&body_text(res).await).unwrap();
        assert!(yaml.get("x-xp").is_none(), "uri={uri} must strip x-xp");
        let group_names = yaml
            .get("proxy-groups")
            .and_then(YamlValue::as_sequence)
            .expect("proxy-groups must exist")
            .iter()
            .filter_map(|g| g.get("name").and_then(YamlValue::as_str))
            .collect::<Vec<_>>();
        assert!(
            !group_names
                .iter()
                .any(|name| REGION_GROUP_NAMES.contains(name)),
            "uri={uri} must omit region groups: {group_names:?}"
        );
        let rule_url = yaml["rule-providers"]["ads"]["url"]
            .as_str()
            .expect("rule provider url must remain");
        if expect_mirror {
            assert!(
                rule_url.contains("/api/mihomo/resources/"),
                "mirror route must rewrite url: {rule_url}"
            );
        } else {
            assert_eq!(rule_url, "https://rules.example/ads.yaml");
        }
    }
}
