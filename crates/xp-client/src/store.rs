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
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The document holds endpoint credentials. Creating it at the mode it is meant to
        // keep closes the window a later chmod would leave, and a crash inside that window
        // would otherwise leave a world-readable file behind.
        options.mode(0o600);
    }
    let mut file = options
        .open(temp)
        .with_context(|| format!("open {}", temp.display()))?;
    #[cfg(unix)]
    {
        // A staging file left by an older build may already exist with a looser mode;
        // `mode` only applies at creation.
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

/// The admin credential, created on first start and reused afterwards.
///
/// It lives beside the document, so it is the same private material and is written with the
/// same care: created at 0600 by the open itself, never written first and chmodded after.
pub fn ensure_token(config_path: &Path) -> Result<String> {
    let path = config_path.with_file_name("token");
    if let Ok(token) = std::fs::read_to_string(&path) {
        let token = token.trim().to_owned();
        if token.len() >= 32 {
            // A file that predates the private mode, or was copied in wide, is narrowed on
            // every start instead of being trusted.
            restrict(&path)?;
            return Ok(token);
        }
    }
    let mut raw = [0u8; 24];
    {
        use std::io::Read;
        let mut file = std::fs::File::open("/dev/urandom").context("open /dev/urandom")?;
        file.read_exact(&mut raw).context("read /dev/urandom")?;
    }
    let token = hex::encode(raw);
    // A regenerated token must not be written through an existing inode: `mode` applies only
    // at creation, so a wide or stale file kept its permissions until `restrict` ran. The
    // invalid file is removed first and the new one created exclusively at 0600.
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("remove {}", path.display()));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).context("create token file")?;
    file.write_all(format!("{token}\n").as_bytes())
        .context("write token file")?;
    file.sync_all().context("sync token file")?;
    restrict(&path)?;
    Ok(token)
}

fn restrict(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict {}", path.display()))?;
    }
    Ok(())
}

/// Returns a stable device label stored atomically beside `config_path` (mode 0600).
pub fn ensure_device_id(config_path: &Path) -> Result<String> {
    let _guard = SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = config_path.with_file_name("device-id");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            restrict(&path)?;
            return Ok(trimmed.to_owned());
        }
    }
    let directory = path.parent().context("device-id path has no parent")?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let id = crate::refresh::new_device_id(&path);
    let temp = directory.join(format!(".device-id.{}.tmp", std::process::id()));
    let payload = format!("{id}\n");
    if let Err(error) =
        stage(&temp, payload.as_bytes()).and_then(|()| publish(&temp, &path, directory))
    {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(id)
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
                cache_max_size: 512,
                ..DnsConfig::default()
            },
            sniffer: Default::default(),
            diagnostics: Default::default(),
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            projection: None,
            reality_private_key: None,
            vlan_peer_private_key: None,
            vlan_peer_name: None,
            vlan_mounts: std::collections::BTreeMap::new(),
            ingress: None,
            routing: crate::routing::RoutingConfig::default(),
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
