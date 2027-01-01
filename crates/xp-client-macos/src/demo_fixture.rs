//! Isolated deterministic demo fixture for offline macOS UI verification.

use anyhow::Result;
use std::path::{Path, PathBuf};
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;

const DEMO_MIHOMO: &str = r#"
mode: rule
proxies:
  - name: 香港 01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
  - name: 香港 02
    type: ss
    server: 198.51.100.11
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AwMDAwMDAwMDAwMDAwMDAw=="
  - name: 东京 01
    type: ss
    server: 198.51.100.12
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:BAQEBAQEBAQEBAQEBAQEBA=="
  - name: 新加坡 01
    type: ss
    server: 198.51.100.13
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:BQUFBQUFBQUFBQUFBQUFBQ=="
proxy-groups:
  - name: 🛬 香港 01
    type: select
    proxies:
      - 香港 01
  - name: 🛬 香港 02
    type: select
    proxies:
      - 香港 02
  - name: 🛬 东京 01
    type: select
    proxies:
      - 东京 01
  - name: 🛬 新加坡 01
    type: select
    proxies:
      - 新加坡 01
  - name: 节点选择
    type: select
    proxies:
      - 自动测速
      - 故障回退
      - 香港 01
      - 香港 02
      - 东京 01
      - 新加坡 01
  - name: AI 服务
    type: select
    proxies:
      - 东京 01
      - 新加坡 01
      - 节点选择
  - name: 开发工具
    type: select
    proxies:
      - 节点选择
      - 香港 01
      - 东京 01
      - DIRECT
  - name: 漏网之鱼
    type: select
    proxies:
      - 节点选择
      - 自动测速
      - DIRECT
      - REJECT
  - name: 自动测速
    type: url-test
    proxies:
      - 香港 01
      - 香港 02
      - 东京 01
      - 新加坡 01
    interval: 300
    tolerance: 50
  - name: 故障回退
    type: fallback
    proxies:
      - 香港 01
      - 香港 02
      - 东京 01
    interval: 180
rules:
  - GEOSITE,category-ads-all,REJECT
  - DOMAIN-SUFFIX,github.com,开发工具
  - DOMAIN-SUFFIX,apple.com,DIRECT
  - DST-PORT,443,节点选择
  - MATCH,漏网之鱼
"#;

/// Seeds a deterministic offline Mihomo configuration inside `root_dir`.
pub async fn seed_demo_session(root_dir: &Path) -> Result<(PathBuf, ClientSession)> {
    std::fs::create_dir_all(root_dir)?;
    let config_path = root_dir.join("config.json");
    let mut session = ClientSession::load_or_init(config_path.clone(), ResourceProfile::Soft)?;
    session.import_text_or_url(DEMO_MIHOMO).await?;
    session
        .save_local_rules_raw(
            "# 本地规则优先于订阅规则\nDOMAIN-SUFFIX,internal.corp,DIRECT\nPROCESS-NAME,claude,AI 服务",
        )
        .await?;
    Ok((config_path, session))
}
