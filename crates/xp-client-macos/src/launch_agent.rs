//! Per-user macOS `LaunchAgents` manager backing the "Launch at login" preference.

use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const LAUNCH_AGENT_LABEL: &str = "cc.ivanli.xp.client";

/// Manages `~/Library/LaunchAgents/cc.ivanli.xp.client.plist` atomically.
pub struct MacosLaunchAgent {
    plist_path: PathBuf,
}

impl MacosLaunchAgent {
    pub fn new(plist_path: PathBuf) -> Self {
        Self { plist_path }
    }

    pub fn default_for_user() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            plist_path: home.join(format!("Library/LaunchAgents/{LAUNCH_AGENT_LABEL}.plist")),
        }
    }

    pub fn plist_path(&self) -> &Path {
        &self.plist_path
    }

    pub fn is_enabled(&self) -> bool {
        self.plist_path.exists()
    }

    pub fn set_enabled(&self, enabled: bool, exec_path: &Path) -> Result<()> {
        if !enabled {
            return match std::fs::remove_file(&self.plist_path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err).context("remove launch agent plist"),
            };
        }
        let dir = self
            .plist_path
            .parent()
            .context("launch agent plist has no parent")?;
        std::fs::create_dir_all(dir)?;
        let content = render_launch_agent_plist(exec_path);
        let tmp = dir.join(format!(".xp-launch-agent.{}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.plist_path)?;
        Ok(())
    }
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn render_launch_agent_plist(exec_path: &Path) -> String {
    let escaped = xml_escape(&exec_path.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCH_AGENT_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enables_and_disables_launch_agent_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("xp-launch-agent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cc.ivanli.xp.client.plist");
        let agent = MacosLaunchAgent::new(path.clone());
        assert!(!agent.is_enabled());

        let bin = Path::new("/Applications/XP.app/Contents/MacOS/xp-client-desktop");
        agent.set_enabled(true, bin).unwrap();
        assert!(agent.is_enabled());
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains(LAUNCH_AGENT_LABEL));
        assert!(saved.contains(&bin.display().to_string()));

        agent.set_enabled(false, bin).unwrap();
        assert!(!agent.is_enabled());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
