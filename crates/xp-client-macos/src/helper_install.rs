//! Admin-prompted installer for the minimal root-owned macOS `xp-tun-helper` daemon.

use crate::system_proxy::{CommandRunner, OsCommandRunner};
use crate::tun_helper::TunHelperClient;
use anyhow::{Context, Result, bail};
use std::net::IpAddr;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const HELPER_LABEL: &str = "cc.ivanli.xp.tun-helper";
pub const INSTALLED_HELPER_PATH: &str = "/Library/PrivilegedHelperTools/cc.ivanli.xp.tun-helper";
pub const INSTALLED_PLIST_PATH: &str = "/Library/LaunchDaemons/cc.ivanli.xp.tun-helper.plist";

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Renders the root-only LaunchDaemon plist referencing the root-owned helper binary.
pub fn render_helper_plist(socket_path: &Path, allowed_uid: u32) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{HELPER_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{INSTALLED_HELPER_PATH}</string>
    <string>--socket</string>
    <string>{}</string>
    <string>--allowed-uid</string>
    <string>{allowed_uid}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>
"#,
        socket_path.display()
    )
}

/// Builds the privileged install script invoked once via `osascript`.
pub fn build_install_shell_command(
    helper_src: &Path,
    socket_path: &Path,
    allowed_uid: u32,
) -> Result<String> {
    let src = helper_src
        .to_str()
        .context("helper binary path is not valid UTF-8")?;
    let plist = render_helper_plist(socket_path, allowed_uid);
    let tmp_plist = format!("/tmp/xp-tun-helper.{}.plist", std::process::id());
    Ok(format!(
        "install -d -o root -g wheel -m 0755 /Library/PrivilegedHelperTools && \
         install -o root -g wheel -m 0755 {src} {dst} && \
         cat <<'XP_PLIST_EOF' > {tmp}\n{plist}XP_PLIST_EOF\n\
         install -o root -g wheel -m 0644 {tmp} {plist_dst} && \
         rm -f {tmp} && \
         (launchctl bootout system/{label} >/dev/null 2>&1 || true) && \
         launchctl bootstrap system {plist_dst}",
        src = shell_quote(src),
        dst = shell_quote(INSTALLED_HELPER_PATH),
        tmp = shell_quote(&tmp_plist),
        plist_dst = shell_quote(INSTALLED_PLIST_PATH),
        label = HELPER_LABEL,
    ))
}

/// Builds `osascript` arguments requesting one macOS administrator prompt.
pub fn build_osascript_args(shell_cmd: &str) -> Vec<String> {
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    vec![
        "-e".to_owned(),
        format!("do shell script \"{escaped}\" with administrator privileges"),
    ]
}

/// Installs and bootstraps `xp-tun-helper`, translating user cancellation clearly.
pub fn install_helper_with_admin_prompt(
    runner: &dyn CommandRunner,
    helper_src: &Path,
    socket_path: &Path,
    allowed_uid: u32,
) -> Result<()> {
    let cmd = build_install_shell_command(helper_src, socket_path, allowed_uid)?;
    let args = build_osascript_args(&cmd);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(err) = runner.run("/usr/bin/osascript", &refs) {
        let msg = err.to_string();
        if msg.contains("-128") || msg.contains("User canceled") || msg.contains("User cancelled") {
            bail!("已取消管理员授权，未开启 TUN 模式");
        }
        return Err(err).context("install privileged TUN helper");
    }
    Ok(())
}

/// Returns true when the installed helper binary is missing or differs from the bundled copy.
pub fn installed_helper_needs_update(bundled: &Path, installed: &Path) -> bool {
    let Ok(bundled_bytes) = std::fs::read(bundled) else {
        return false;
    };
    match std::fs::read(installed) {
        Ok(installed_bytes) => bundled_bytes != installed_bytes,
        Err(_) => true,
    }
}

fn wait_for_helper_open(
    socket_path: &Path,
    mtu: u16,
    bypass_ips: &[IpAddr],
) -> Result<(TunHelperClient, OwnedFd)> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(ok) = TunHelperClient::open(socket_path, mtu, bypass_ips.to_vec()) {
            return Ok(ok);
        }
        if Instant::now() >= deadline {
            bail!("TUN helper 已安装但未能连接 {}", socket_path.display());
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Opens the helper socket, optionally prompting once to install or upgrade the bundled daemon.
pub fn ensure_helper_and_open(
    socket_path: &Path,
    mtu: u16,
    bypass_ips: Vec<IpAddr>,
    allow_install_prompt: bool,
) -> Result<(TunHelperClient, OwnedFd)> {
    if allow_install_prompt
        && socket_path == Path::new(crate::tun_helper::DEFAULT_HELPER_SOCKET)
        && let Some(helper_src) = find_bundled_helper()
    {
        let installed = Path::new(INSTALLED_HELPER_PATH);
        if installed.exists() && installed_helper_needs_update(&helper_src, installed) {
            let uid = unsafe { libc::geteuid() };
            install_helper_with_admin_prompt(&OsCommandRunner, &helper_src, socket_path, uid)?;
            return wait_for_helper_open(socket_path, mtu, &bypass_ips);
        }
    }
    let first_err = match TunHelperClient::open(socket_path, mtu, bypass_ips.clone()) {
        Ok(ok) => return Ok(ok),
        Err(err) => err,
    };
    if !allow_install_prompt || !should_offer_install(&first_err) {
        return Err(first_err);
    }
    let Some(helper_src) = find_bundled_helper() else {
        return Err(first_err)
            .context("未找到内置 xp-tun-helper，请先运行 scripts/macos/install-tun-helper.sh");
    };
    let uid = unsafe { libc::geteuid() };
    install_helper_with_admin_prompt(&OsCommandRunner, &helper_src, socket_path, uid)?;
    wait_for_helper_open(socket_path, mtu, &bypass_ips)
}

fn should_offer_install(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("No such file or directory") || text.contains("Connection refused")
}

pub fn find_bundled_helper() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let sibling = exe.parent()?.join("xp-tun-helper");
    sibling.is_file().then_some(sibling)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingRunner {
        fail: Option<&'static str>,
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl CommandRunner for RecordingRunner {
        fn run(&self, program: &str, args: &[&str]) -> Result<String> {
            self.calls.lock().expect("calls").push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            if let Some(msg) = self.fail {
                bail!("{msg}");
            }
            Ok(String::new())
        }
    }

    #[test]
    fn install_command_targets_root_owned_privileged_helper_tools() {
        let cmd = build_install_shell_command(
            Path::new("/Applications/XP.app/Contents/MacOS/xp-tun-helper"),
            Path::new("/var/run/xp-tun-helper.sock"),
            501,
        )
        .unwrap();
        assert!(cmd.contains("/Library/PrivilegedHelperTools/cc.ivanli.xp.tun-helper"));
        assert!(cmd.contains("/Library/LaunchDaemons/cc.ivanli.xp.tun-helper.plist"));
        assert!(cmd.contains("--allowed-uid"));
        assert!(cmd.contains("501"));
        assert!(cmd.contains("launchctl bootstrap system"));
        assert!(!cmd.contains("XP.app/Contents/MacOS/xp-tun-helper</string>"));
    }

    #[test]
    fn user_cancel_maps_to_clear_chinese_error() {
        let runner = RecordingRunner {
            fail: Some("execution error: User canceled. (-128)"),
            calls: Mutex::new(Vec::new()),
        };
        let err = install_helper_with_admin_prompt(
            &runner,
            Path::new("/tmp/xp-tun-helper"),
            Path::new("/var/run/xp-tun-helper.sock"),
            501,
        )
        .expect_err("must report cancel");
        assert!(err.to_string().contains("已取消管理员授权"), "{err}");
    }

    #[test]
    fn installed_helper_update_check_compares_binary_bytes() {
        let dir = std::env::temp_dir().join(format!("xp-helper-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bundled = dir.join("bundled");
        let installed = dir.join("installed");
        std::fs::write(&bundled, b"helper-v2").unwrap();
        assert!(installed_helper_needs_update(&bundled, &installed));
        std::fs::write(&installed, b"helper-v1").unwrap();
        assert!(installed_helper_needs_update(&bundled, &installed));
        std::fs::write(&installed, b"helper-v2").unwrap();
        assert!(!installed_helper_needs_update(&bundled, &installed));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
