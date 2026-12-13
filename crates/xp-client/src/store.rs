//! Atomic configuration persistence (ADR 0051).

use crate::config::ClientConfig;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::Path;

/// Writes the document through a same-directory temp file and rename.
pub fn save(path: &Path, config: &ClientConfig) -> Result<()> {
    let directory = path.parent().context("config path has no parent")?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let temp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(config).context("encode config")?;
    {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&temp)
            .with_context(|| format!("open {}", temp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&data)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path).with_context(|| format!("replace {}", path.display()))?;
    if let Ok(directory_handle) = std::fs::File::open(directory) {
        let _ = directory_handle.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DnsConfig, LimitsConfig, TunConfig};

    fn config() -> ClientConfig {
        ClientConfig {
            schema_version: 1,
            wan_iface: None,
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 256,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                upstream: "1.1.1.1:53".into(),
                cache_entries: 512,
            },
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            reality_private_key: None,
        }
    }

    #[test]
    fn writes_private_file_and_roundtrips() {
        let directory =
            std::env::temp_dir().join(format!("xp-client-store-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let path = directory.join("config.json");
        save(&path, &config()).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"schema_version\": 1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let loaded = ClientConfig::load(&path).expect("load");
        assert_eq!(loaded.tun.name, "xp0");
        std::fs::remove_dir_all(&directory).ok();
    }
}
