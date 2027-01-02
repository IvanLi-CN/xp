use super::*;
use crate::config::{ClientIngressMode, TransportConfig};

const MIHOMO_SAMPLE: &str = r#"
mode: rule
proxies:
  - name: HK-01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
  - name: JP-01
    type: ss
    server: 198.51.100.11
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AwMDAwMDAwMDAwMDAwMDAw=="
proxy-groups:
  - name: SelectGroup
    type: select
    proxies:
      - Auto
      - HK-01
      - JP-01
  - name: Auto
    type: url-test
    proxies:
      - HK-01
      - JP-01
    interval: 60
    tolerance: 50
rules:
  - GEOSITE,category-ads-all,REJECT
  - DOMAIN-SUFFIX,example.com,SelectGroup
  - MATCH,SelectGroup
"#;

const PROJECTION_FIXTURE: &str =
    include_str!("../../../docs/specs/managed-client/fixtures/projection-v1.json");

const VALID_PROJECTION: &str = r#"{
  "schema_version": 1,
  "generation": "gen-1",
  "endpoints": [
    {
      "id": "ep-ss-1",
      "name": "HK-01",
      "address": "198.51.100.10:8388",
      "transport": {
        "kind": "ss2022",
        "server_psk": "AQEBAQEBAQEBAQEBAQEBAQ==",
        "user_psk": "AgICAgICAgICAgICAgICAg=="
      }
    }
  ],
  "policy": {
    "interval_secs": 3600,
    "preferred_selected": "ep-ss-1",
    "names": {}
  },
  "quota": {
    "read_only": true,
    "usage_included": false,
    "limits": [
      {
        "node_id": "node-a",
        "quota_limit_bytes": 536870912000,
        "quota_reset": {
          "policy": "monthly",
          "day_of_month": 1,
          "tz_offset_minutes": null
        }
      }
    ]
  }
}"#;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "xp-client-session-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn config_path(&self) -> PathBuf {
        self.0.join("config.json")
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn mihomo_import_and_group_selection_roundtrip() {
    let dir = ScratchDir::new("mihomo");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let imported = session.import_text_or_url(MIHOMO_SAMPLE).await.unwrap();
    assert_eq!(imported, 2);

    let view = session.snapshot_view(false);
    assert!(view.is_mihomo_feed);
    assert!(!view.has_quota);
    assert_eq!(view.groups.len(), 3);
    assert_eq!(view.groups[0].name, "SelectGroup");
    assert_eq!(view.diagnostics.len(), 1);
    assert!(view.diagnostics[0].reason.contains("GEOSITE"));

    session
        .select_group_member("SelectGroup", "JP-01")
        .await
        .unwrap();
    let reloaded = ClientSession::load_or_init(path, ResourceProfile::Soft).unwrap();
    let reloaded_view = reloaded.snapshot_view(false);
    let sel = reloaded_view
        .groups
        .iter()
        .find(|g| g.name == "SelectGroup")
        .unwrap();
    assert!(sel.members.iter().any(|m| m.name == "JP-01" && m.selected));
}

#[tokio::test]
async fn raw_local_rules_reject_invalid_lines_without_mutating_state() {
    let dir = ScratchDir::new("rules");
    let mut session =
        ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft).unwrap();
    session.import_text_or_url(MIHOMO_SAMPLE).await.unwrap();

    let count = session
        .save_local_rules_raw("# comment\nDOMAIN-SUFFIX,internal.corp,DIRECT\nDOMAIN,a.io,JP-01")
        .await
        .unwrap();
    assert_eq!(count, 2);

    let err = session
        .save_local_rules_raw("GEOSITE,cn,DIRECT")
        .await
        .expect_err("GEOSITE must be rejected");
    assert!(err.to_string().contains("GEOSITE"));
    assert_eq!(
        session
            .snapshot_view(false)
            .local_rules_text
            .lines()
            .count(),
        3
    );

    let err = session
        .save_local_rules_raw("DOMAIN,a.com,DIRECT,no-resolve")
        .await
        .expect_err("DOMAIN with no-resolve must fail");
    assert!(err.to_string().contains("no extra parameters"), "{err}");
}

#[tokio::test]
async fn projection_persists_quota_clears_on_mihomo_and_handles_empty() {
    // Also verify shared fixture schema keeps quota limits intact.
    let fixture_report = crate::subscription::import_projection(
        PROJECTION_FIXTURE,
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    )
    .expect("shared projection fixture must parse");
    assert!(
        fixture_report
            .policy
            .as_ref()
            .and_then(|p| p.quota.as_ref())
            .is_some_and(|q| !q.limits.is_empty())
    );

    let dir = ScratchDir::new("proj");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let count = session
        .import_text_or_url_offline(VALID_PROJECTION)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let view = session.snapshot_view(false);
    assert!(view.has_quota);
    assert!(!view.is_mihomo_feed);
    assert_eq!(view.routing_mode, RoutingMode::Rule);
    assert!(view.groups.iter().any(|g| g.name == "🚀 节点选择"));
    assert!(view.groups.iter().any(|g| g.name.starts_with("🛬 ")));
    assert!(
        session
            .config()
            .routing
            .proxy_groups
            .iter()
            .any(|g| g.name == "💎 高质量")
    );

    // Switching to Mihomo clears cached projection quota.
    session.import_text_or_url(MIHOMO_SAMPLE).await.unwrap();
    assert!(!session.snapshot_view(false).has_quota);
    assert!(session.config().projection.is_none());

    // Authoritative empty projection writes disk first and stops cleanly.
    let empty_proj = r#"{
      "schema_version": 1,
      "generation": "empty-gen",
      "endpoints": [],
      "policy": { "interval_secs": 3600 },
      "quota": { "read_only": true, "usage_included": false, "limits": [] }
    }"#;
    let count = session
        .import_text_or_url_offline(empty_proj)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert!(!session.is_connected());
    assert!(session.snapshot_view(false).last_sync_error.is_none());
    let loaded = ClientConfig::load(&path).unwrap();
    assert!(loaded.endpoints.is_empty());
    assert!(loaded.routing.proxy_groups.is_empty());
    assert!(loaded.routing.subscription_rules.is_empty());
}

#[tokio::test]
async fn ingress_mode_and_disallowed_apps_persist() {
    let dir = ScratchDir::new("ingress");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session
        .set_ingress_mode(ClientIngressMode::Tun)
        .await
        .unwrap();
    session
        .set_disallowed_apps(vec!["com.example.bank".to_owned()])
        .await
        .unwrap();
    let loaded = ClientSession::load_or_init(path, ResourceProfile::Soft).unwrap();
    assert_eq!(
        loaded.snapshot_view(false).ingress_mode,
        ClientIngressMode::Tun
    );
    assert_eq!(
        loaded.snapshot_view(false).disallowed_apps,
        vec!["com.example.bank".to_owned()]
    );
    assert!(matches!(
        TransportConfig::Ss2022 {
            server_psk: String::new(),
            user_psk: String::new(),
        },
        TransportConfig::Ss2022 { .. }
    ));
}

#[tokio::test]
async fn mihomo_hidden_groups_and_empty_region_groups_render_cleanly() {
    let sample = r#"
mode: rule
proxies:
  - name: hk2-reality
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
proxy-groups:
  - name: EmptyJP
    type: select
    hidden: true
    proxies:
      - REJECT
  - name: HiddenHKPool
    type: url-test
    hidden: true
    proxies:
      - hk2-reality
  - name: 🔒 HongKong
    type: select
    proxies:
      - HiddenHKPool
  - name: 🚀 节点选择
    type: select
    proxies:
      - EmptyJP
      - 🔒 HongKong
rules:
  - MATCH,🚀 节点选择
"#;
    let dir = ScratchDir::new("hidden-groups");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session.import_text_or_url(sample).await.unwrap();
    let mut cfg = session.config().clone();
    cfg.subscription = Some(crate::config::SubscriptionConfig {
        url: "https://example.invalid/sub.yaml".to_owned(),
        updated_at: "2026-12-28T00:00:00Z".to_owned(),
        interval_secs: None,
        import_profile_network: false,
    });
    crate::store::save(&path, &cfg).unwrap();
    let session = ClientSession::load_or_init(path, ResourceProfile::Soft).unwrap();

    let view = session.snapshot_view(false);
    assert!(view.is_mihomo_feed);
    assert!(view.groups.iter().all(|g| g.name != "EmptyJP"));
    assert!(view.groups.iter().all(|g| g.name != "HiddenHKPool"));
    assert!(view.target_chips.iter().all(|t| t != "EmptyJP"));
    assert!(view.target_chips.iter().all(|t| t != "HiddenHKPool"));
    assert!(
        view.subscription_meta.contains("已加载 2 个策略组"),
        "unexpected subscription_meta: {}",
        view.subscription_meta
    );
    assert!(
        view.primary_group_meta.contains("共 2 个策略组"),
        "unexpected primary_group_meta: {}",
        view.primary_group_meta
    );

    let main = view
        .groups
        .iter()
        .find(|g| g.name == "🚀 节点选择")
        .expect("main select group");
    assert_eq!(main.resolution_text, "🔒 HongKong -> hk2-reality");
    assert!(
        main.members
            .iter()
            .any(|m| m.name == "🔒 HongKong" && m.selected)
    );
    assert!(
        view.primary_group_meta
            .contains("🚀 节点选择 -> 🔒 HongKong -> hk2-reality"),
        "unexpected primary_group_meta: {}",
        view.primary_group_meta
    );
}

#[tokio::test]
async fn failed_import_reload_rolls_back_disk_and_keeps_memory_config() {
    let initial = r#"
mode: rule
dns:
  nameserver:
    - 127.0.0.1:9
proxies:
  - name: InitialSS
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
rules:
  - MATCH,InitialSS
"#;
    let bad_reload = r#"
mode: rule
proxies:
  - name: BrokenHost
    type: ss
    server: unresolvable.invalid
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
rules:
  - MATCH,BrokenHost
"#;
    let dir = ScratchDir::new("atomic-import");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session.import_text_or_url(initial).await.unwrap();
    let mut cfg = session.config().clone();
    cfg.dns.proxy_server_nameserver = vec!["198.51.100.53:9".to_owned()];
    crate::store::save(&path, &cfg).unwrap();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    // Point the active runtime at an unreachable non-loopback DNS so reload fails
    // resolving hostname.
    let prot = xp_transport::socket_protector_fn(|_fd, _v6| {
        Err(std::io::Error::other("mock dns blocked"))
    });
    session
        .connect(Some(prot))
        .await
        .expect("connect literal ip");
    let orig_ids: Vec<String> = session
        .config()
        .endpoints
        .iter()
        .map(|e| e.id.clone())
        .collect();

    let err = session
        .import_text_or_url(bad_reload)
        .await
        .expect_err("reload failure must abort import");
    assert!(!err.to_string().is_empty());
    let mem_ids: Vec<String> = session
        .config()
        .endpoints
        .iter()
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(mem_ids, orig_ids);
    let saved = crate::config::ClientConfig::load(&path).unwrap();
    let disk_ids: Vec<String> = saved.endpoints.iter().map(|e| e.id.clone()).collect();
    assert_eq!(disk_ids, orig_ids);
    session.disconnect().await;
}

fn projection_with_nodes(generation: &str, endpoints: &[(&str, &str, &str, &str)]) -> String {
    let entries: Vec<serde_json::Value> = endpoints
        .iter()
        .map(|(id, node_id, node_name, kind)| {
            let transport = match *kind {
                "hysteria2" => serde_json::json!({
                    "kind": "hysteria2",
                    "server_name": "edge.example.com",
                    "auth": "u:p",
                }),
                _ => serde_json::json!({
                    "kind": "ss2022",
                    "server_psk": "AQEBAQEBAQEBAQEBAQEBAQ==",
                    "user_psk": "AgICAgICAgICAgICAgICAg==",
                }),
            };
            serde_json::json!({
                "id": id,
                "name": format!("{node_name}-{kind}"),
                "node_id": node_id,
                "node_name": node_name,
                "address": format!("{node_name}.example.com:8443"),
                "transport": transport,
            })
        })
        .collect();
    serde_json::json!({
        "schema_version": 1,
        "generation": generation,
        "endpoints": entries,
        "policy": { "interval_secs": 3600, "names": {} },
        "quota": { "read_only": true, "usage_included": false, "limits": [] },
    })
    .to_string()
}

#[tokio::test]
async fn projection_refresh_keeps_live_group_selections_and_drops_vanished_ones() {
    let dir = ScratchDir::new("proj-refresh");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g1",
            &[
                ("us3-ss", "n3", "us3", "ss2022"),
                ("hk2-ss", "n1", "hk2", "ss2022"),
            ],
        ))
        .await
        .unwrap();
    session
        .select_group_member("🔒 高质量", "🛬 us3")
        .await
        .unwrap();
    session
        .select_group_member("🚀 节点选择", "🛬 hk2")
        .await
        .unwrap();

    // A node gaining another protocol keeps its group, so both pins survive.
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g2",
            &[
                ("us3-ss", "n3", "us3", "ss2022"),
                ("us3-hy2", "n3", "us3", "hysteria2"),
                ("hk2-ss", "n1", "hk2", "ss2022"),
            ],
        ))
        .await
        .unwrap();
    let selections = &session.config().routing.group_selections;
    assert_eq!(
        selections.get("🔒 高质量").map(String::as_str),
        Some("🛬 us3")
    );
    assert_eq!(
        selections.get("🚀 节点选择").map(String::as_str),
        Some("🛬 hk2")
    );
    let us3 = session
        .config()
        .routing
        .proxy_groups
        .iter()
        .find(|g| g.name == "🛬 us3")
        .expect("us3 group");
    assert_eq!(us3.proxies, vec!["us3-hy2", "us3-ss", "us3-ss-chain"]);
    assert!(
        session
            .config()
            .routing
            .proxy_groups
            .iter()
            .any(|g| g.name == "🛣️ us3" && g.proxies == vec!["hk2-ss"])
    );

    // A node that left the projection loses only the pin that pointed at it, and single-node
    // projections drop relay groups and chain endpoints cleanly.
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g3",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    let selections = &session.config().routing.group_selections;
    assert_eq!(
        selections.get("🔒 高质量").map(String::as_str),
        Some("🛬 us3")
    );
    assert!(!selections.contains_key("🚀 节点选择"), "{selections:?}");
    assert!(
        session
            .config()
            .routing
            .proxy_groups
            .iter()
            .all(|g| g.name != "🛬 hk2" && g.name != "🛣️ us3")
    );
    assert!(
        session
            .config()
            .endpoints
            .iter()
            .all(|ep| ep.server.dialer_proxy.is_none())
    );
    let reloaded = ClientConfig::load(&path).unwrap();
    assert_eq!(reloaded.routing.group_selections, *selections);
}

#[tokio::test]
async fn projection_endpoints_carry_node_identity_into_the_config() {
    let dir = ScratchDir::new("proj-identity");
    let mut session =
        ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g1",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    let endpoint = &session.config().endpoints[0];
    assert_eq!(endpoint.node_id.as_deref(), Some("n3"));
    assert_eq!(endpoint.node_name.as_deref(), Some("us3"));
}

#[tokio::test]
async fn local_rules_targeting_blueprint_groups_survive_node_removal_and_empty_projection() {
    let dir = ScratchDir::new("proj-local-rule-deps");
    let mut session =
        ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g1",
            &[
                ("us3-ss", "n3", "us3", "ss2022"),
                ("hk2-ss", "n2", "hk2", "ss2022"),
            ],
        ))
        .await
        .unwrap();
    session
        .save_local_rules_raw("DOMAIN-SUFFIX,work.example,🛬 hk2\nMATCH,🚀 节点选择")
        .await
        .unwrap();

    // Node hk2 removed -> 🛬 hk2 becomes a fail-closed REJECT group.
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g2",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    let hk2 = session
        .config()
        .routing
        .proxy_groups
        .iter()
        .find(|g| g.name == "🛬 hk2")
        .expect("referenced hk2 group kept fail-closed");
    assert_eq!(hk2.proxies, vec!["REJECT"]);

    // Empty projection -> referenced groups stay fail-closed and summary says no rules.
    session
        .import_text_or_url_offline(&projection_with_nodes("g3", &[]))
        .await
        .unwrap();
    assert!(session.config().endpoints.is_empty());
    let main = session
        .config()
        .routing
        .proxy_groups
        .iter()
        .find(|g| g.name == "🚀 节点选择")
        .expect("referenced main group kept fail-closed");
    assert_eq!(main.proxies, vec!["REJECT"]);
    assert!(main.hidden);
    assert!(!session.config().core_can_run_with(ResourceProfile::Soft));
    let view = session.snapshot_view(false);
    assert!(
        view.rules_summary.contains("托管投影无订阅规则"),
        "unexpected rules_summary: {}",
        view.rules_summary
    );
}

#[tokio::test]
async fn active_projection_refresh_preserves_explicit_mode_and_empty_view_summary() {
    let dir = ScratchDir::new("proj-mode-keep");
    let mut session =
        ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g1",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    assert_eq!(session.config().routing.mode, RoutingMode::Rule);

    session.set_routing_mode(RoutingMode::Direct).await.unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g2",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    assert_eq!(session.config().routing.mode, RoutingMode::Direct);

    // Empty projection preserves Direct mode and renders the empty-projection summary.
    session
        .import_text_or_url_offline(&projection_with_nodes("g3", &[]))
        .await
        .unwrap();
    assert_eq!(session.config().routing.mode, RoutingMode::Direct);
    let view = session.snapshot_view(false);
    assert!(
        view.rules_summary.contains("托管投影无订阅规则"),
        "unexpected rules_summary: {}",
        view.rules_summary
    );

    // Recovering from empty projection preserves explicit Direct mode.
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g4",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    assert_eq!(session.config().routing.mode, RoutingMode::Direct);
}

#[test]
fn preserve_local_rule_deps_handles_geoip_case_and_endpoint_name_collisions() {
    use crate::config::{Endpoint, ServerConfig, TransportConfig};
    use crate::daemon_util::preserve_local_rule_dependencies;
    use crate::policy_groups::{GroupType, ProxyGroup};
    use std::collections::BTreeMap;

    let dir = ScratchDir::new("proj-local-deps-case-collision");
    let base = ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft)
        .unwrap()
        .config()
        .clone();
    let mk_group = |name: &str| ProxyGroup {
        name: name.to_owned(),
        kind: GroupType::Select,
        proxies: vec!["DIRECT".to_owned()],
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
    };
    let prev_groups = vec![mk_group("ep-match")];
    let prev_geoip = BTreeMap::from([("CN".to_owned(), vec!["1.0.0.0/8".to_owned()])]);

    let mut cleared = base.clone();
    cleared.routing.rules = vec!["GEOIP,CN,DIRECT".to_owned(), "MATCH,ep-match".to_owned()];
    preserve_local_rule_dependencies(
        &mut cleared,
        &prev_groups,
        &BTreeMap::new(),
        &prev_geoip,
        &[],
    );
    assert!(cleared.routing.geoip.contains_key("cn"));
    let stub = cleared
        .routing
        .proxy_groups
        .iter()
        .find(|g| g.name == "ep-match")
        .expect("missing stub group");
    assert!(stub.hidden);
    assert_eq!(stub.proxies, vec!["REJECT"]);

    let mut colliding = base;
    colliding.routing.rules = vec!["GEOIP,CN,DIRECT".to_owned(), "MATCH,ep-match".to_owned()];
    colliding
        .routing
        .geoip
        .insert("CN".to_owned(), vec!["2.0.0.0/8".to_owned()]);
    let incoming = vec![Endpoint {
        id: "ep-1".to_owned(),
        name: "ep-match".to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: "1.example.com:8388".to_owned(),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
            },
        },
    }];
    colliding.endpoints = incoming.clone();
    preserve_local_rule_dependencies(
        &mut colliding,
        &prev_groups,
        &BTreeMap::new(),
        &prev_geoip,
        &incoming,
    );
    assert!(!colliding.routing.geoip.contains_key("cn"));
    assert!(colliding.routing.proxy_groups.is_empty());
    colliding
        .compile_routing_with(128)
        .expect("no duplicate geoip or colliding stub group");
}

#[tokio::test]
async fn switching_from_projection_to_share_link_or_clash_clears_blueprint_and_resets_mode() {
    let dir = ScratchDir::new("proj-to-raw-clash");
    let mut session =
        ClientSession::load_or_init(dir.config_path(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g1",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    assert_eq!(session.config().routing.mode, RoutingMode::Rule);
    assert!(!session.config().routing.proxy_groups.is_empty());

    // Switching to raw share links clears blueprint policy and resets Rule -> Global.
    let ss_uri = "ss://MjAyMi1ibGFrZTMtYWVzLTEyOC1nY206QVFFQkFRRUJBUUVCQVFFQkFRRUJBUT09\
                  OkFnSUNBZ0lDQWdJQ0FnSUNBZ0lDQWc9PQ==@1.example.com:8388#raw-ss";
    session.import_text_or_url_offline(ss_uri).await.unwrap();
    assert!(session.config().projection.is_none());
    assert!(session.config().routing.proxy_groups.is_empty());
    assert!(session.config().routing.subscription_rules.is_empty());
    assert_eq!(session.config().routing.mode, RoutingMode::Global);

    // Re-enter projection, then switch to proxy-only Clash YAML.
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g2",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    assert_eq!(session.config().routing.mode, RoutingMode::Rule);
    let clash_yaml = concat!(
        "proxies:\n",
        "  - name: clash-ss\n",
        "    type: ss\n",
        "    server: 1.example.com\n",
        "    port: 8388\n",
        "    cipher: 2022-blake3-aes-128-gcm\n",
        "    password: \"AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg==\"\n",
    );
    session
        .import_text_or_url_offline(clash_yaml)
        .await
        .unwrap();
    assert!(session.config().projection.is_none());
    assert!(session.config().routing.proxy_groups.is_empty());
    assert!(session.config().routing.subscription_rules.is_empty());
    assert_eq!(session.config().routing.mode, RoutingMode::Global);
}

#[tokio::test]
async fn group_locks_persist_expose_hidden_groups_and_prune_on_refresh() {
    let dir = ScratchDir::new("group-locks");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g1",
            &[
                ("us3-ss", "n3", "us3", "ss2022"),
                ("hk2-ss", "n1", "hk2", "ss2022"),
            ],
        ))
        .await
        .unwrap();

    let view = session.snapshot_view(false);
    assert!(view.groups.iter().all(|g| !g.hidden));
    for name in ["💎 高质量", "💎 节点选择", "🤯 落地", "🤯 All"] {
        assert!(
            view.hidden_groups
                .iter()
                .any(|g| g.name == name && g.hidden),
            "missing hidden group {name}"
        );
    }

    session
        .lock_group_member("💎 高质量", "🔒 高质量")
        .await
        .unwrap();
    let locked_label = session.lock_group_current("🛬 hk2").await.unwrap();
    assert_eq!(locked_label, "hk2-ss2022");

    let reloaded = ClientSession::load_or_init(path, ResourceProfile::Soft).unwrap();
    let rview = reloaded.snapshot_view(false);
    let hq = rview
        .hidden_groups
        .iter()
        .find(|g| g.name == "💎 高质量")
        .expect("hidden 💎 高质量");
    assert!(hq.locked);
    assert_eq!(hq.locked_member_label, "🔒 高质量");
    assert!(!hq.dry_run_text.is_empty());
    let hk2 = rview
        .groups
        .iter()
        .find(|g| g.name == "🛬 hk2")
        .expect("visible 🛬 hk2");
    assert!(hk2.locked);

    // Refresh dropping hk2 keeps 💎 高质量 lock and prunes 🛬 hk2 lock.
    session
        .import_text_or_url_offline(&projection_with_nodes(
            "g2",
            &[("us3-ss", "n3", "us3", "ss2022")],
        ))
        .await
        .unwrap();
    assert!(
        session
            .config()
            .routing
            .group_locks
            .contains_key("💎 高质量")
    );
    assert!(!session.config().routing.group_locks.contains_key("🛬 hk2"));

    // Unlock clears the persisted lock cleanly.
    session.unlock_group("💎 高质量").await.unwrap();
    assert!(session.config().routing.group_locks.is_empty());
}

#[path = "session_vlan_tests.rs"]
mod vlan_tests;
