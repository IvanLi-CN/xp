//! macOS desktop host integration helpers (system proxy, Keychain, Dock, TUN helper).

pub mod demo_fixture;
pub mod dock;
pub mod helper_install;
pub mod keychain;
pub mod launch_agent;
pub mod macos_dns;
pub mod net_route;
#[cfg(unix)]
pub mod scm_rights;
pub mod system_proxy;
#[cfg(unix)]
pub mod tun_helper;
pub mod vlan_host;
pub mod vlan_route;

use anyhow::Result;
use std::path::PathBuf;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;

/// Loads the client config, quarantining a corrupt existing file and falling back to defaults.
pub fn load_or_recover_session(
    config_path: PathBuf,
    profile: ResourceProfile,
) -> Result<(ClientSession, Option<String>)> {
    match ClientSession::load_or_init(config_path.clone(), profile) {
        Ok(session) => Ok((session, None)),
        Err(err) if config_path.exists() => {
            let corrupt_path = config_path.with_extension("json.corrupt");
            if std::fs::rename(&config_path, &corrupt_path).is_err() {
                let _ = std::fs::remove_file(&config_path);
            }
            eprintln!("xp-client-macos quarantined corrupt config: {err}");
            let fallback = ClientSession::load_or_init(config_path, profile)?;
            Ok((
                fallback,
                Some(format!("配置文件异常，已回退默认配置：{err}")),
            ))
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::load_or_recover_session;
    use xp_client::profile::ResourceProfile;

    #[test]
    fn corrupt_config_quarantines_and_falls_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!("xp-macos-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{ not valid json").unwrap();

        let (_session, warning) =
            load_or_recover_session(cfg_path.clone(), ResourceProfile::Soft).expect("fallback");
        assert!(cfg_path.with_extension("json.corrupt").exists());
        assert!(
            warning
                .as_deref()
                .is_some_and(|msg| msg.contains("已回退默认配置"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
