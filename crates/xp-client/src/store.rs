//! Atomic configuration persistence (ADR 0051).

use crate::config::ClientConfig;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

/// Serializes saves inside one process. The daemon serves every API request in its own
/// task, so two updates can otherwise truncate each other's staging file.
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Writes the document through a private staging file and one atomic rename.
pub fn save(path: &Path, config: &ClientConfig) -> Result<()> {
    let _guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let directory = path.parent().context("config path has no parent")?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let name = path.file_name().context("config path has no file name")?;
    // Per process and per save: a fixed name would let two writers share one staging file.
    let temp = directory.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let data = serde_json::to_vec_pretty(config).context("encode config")?;
    if let Err(error) = stage(&temp, &data).and_then(|()| publish(&temp, path, directory)) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn stage(temp: &Path, data: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(temp)
        .with_context(|| format!("open {}", temp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(data)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn publish(temp: &Path, path: &Path, directory: &Path) -> Result<()> {
    std::fs::rename(temp, path).with_context(|| format!("replace {}", path.display()))?;
    if let Ok(handle) = std::fs::File::open(directory) {
        let _ = handle.sync_all();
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
            projection: None,
            reality_private_key: None,
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("xp-client-store-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        directory
    }

    #[test]
    fn writes_private_file_and_roundtrips() {
        let directory = scratch("roundtrip");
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

    #[test]
    fn concurrent_saves_publish_one_complete_document() {
        let directory = scratch("race");
        let path = directory.join("config.json");
        let threads: Vec<_> = (0..4)
            .map(|index| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut config = config();
                    config.tun.name = format!("xp{index}");
                    save(&path, &config).expect("save");
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("thread");
        }
        let loaded = ClientConfig::load(&path).expect("load after concurrent saves");
        assert!(loaded.tun.name.starts_with("xp"));
        assert!(!loaded.tun.name.is_empty());
        let staged = std::fs::read_dir(&directory)
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(staged, 0, "a failed save must not leave a staging file");
        std::fs::remove_dir_all(&directory).ok();
    }
}
