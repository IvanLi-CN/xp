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
    let count = session.import_text_or_url(VALID_PROJECTION).await.unwrap();
    assert_eq!(count, 1);
    let view = session.snapshot_view(false);
    assert!(view.has_quota);
    assert!(!view.is_mihomo_feed);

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
    let count = session.import_text_or_url(empty_proj).await.unwrap();
    assert_eq!(count, 0);
    assert!(!session.is_connected());
    assert!(session.snapshot_view(false).last_sync_error.is_none());
    let loaded = ClientConfig::load(&path).unwrap();
    assert!(loaded.endpoints.is_empty());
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
    cfg.dns.bootstrap_upstream = Some("127.0.0.1:9".to_owned());
    crate::store::save(&path, &cfg).unwrap();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    // Point the active runtime at unreachable loopback DNS so reload fails resolving hostname.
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
