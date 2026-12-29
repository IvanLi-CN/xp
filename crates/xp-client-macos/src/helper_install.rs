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

/// Validates a path passed into privileged LaunchDaemon install commands or plist strings.
pub fn validate_privileged_path<'a>(path: &'a Path, label: &str) -> Result<&'a str> {
    let raw = path
        .to_str()
        .with_context(|| format!("{label} is not valid UTF-8"))?;
    if raw.is_empty() {
        bail!("{label} must not be empty");
    }
    if !path.is_absolute() {
        bail!("{label} must be an absolute path");
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!("{label} must not contain control characters");
    }
    Ok(raw)
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[usize::from(b0 >> 2)] as char);
        out.push(TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))] as char);
        if chunk.len() > 1 {
            out.push(TABLE[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[usize::from(b2 & 0x3f)] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Renders the root-only LaunchDaemon plist referencing the root-owned helper binary.
pub fn render_helper_plist(socket_path: &Path, allowed_uid: u32) -> Result<String> {
    let sock = validate_privileged_path(socket_path, "helper socket path")?;
    let sock_xml = xml_escape(sock);
    Ok(format!(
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
    <string>{sock_xml}</string>
    <string>--allowed-uid</string>
    <string>{allowed_uid}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>
"#
    ))
}

/// Builds the privileged install script invoked once via `osascript`.
pub fn build_install_shell_command(
    helper_src: &Path,
    socket_path: &Path,
    allowed_uid: u32,
) -> Result<String> {
    let src = validate_privileged_path(helper_src, "helper binary path")?;
    let plist = render_helper_plist(socket_path, allowed_uid)?;
    let plist_b64 = encode_base64(plist.as_bytes());
    Ok(format!(
        "set -eu; \
         /usr/bin/install -d -o root -g wheel -m 0755 \
           /Library/PrivilegedHelperTools /Library/LaunchDaemons; \
         /usr/bin/install -o root -g wheel -m 0755 {src} {dst}; \
         tmp_plist=\"$(/usr/bin/mktemp \
           /Library/LaunchDaemons/.cc.ivanli.xp.tun-helper.plist.XXXXXX)\"; \
         trap '/bin/rm -f \"$tmp_plist\"' EXIT; \
         /usr/bin/printf '%s' {b64} | /usr/bin/base64 -D > \"$tmp_plist\"; \
         /usr/sbin/chown root:wheel \"$tmp_plist\"; \
         /bin/chmod 0644 \"$tmp_plist\"; \
         /bin/mv -f \"$tmp_plist\" {plist_dst}; \
         trap - EXIT; \
         (/bin/launchctl bootout system/{label} >/dev/null 2>&1 || true); \
         /bin/launchctl bootstrap system {plist_dst}",
        src = shell_quote(src),
        dst = shell_quote(INSTALLED_HELPER_PATH),
        b64 = shell_quote(&plist_b64),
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

/// Ensures the privileged helper is installed and up to date before tearing down active proxy.
pub fn ensure_helper_installed(socket_path: &Path, allow_install_prompt: bool) -> Result<()> {
    if !allow_install_prompt || socket_path != Path::new(crate::tun_helper::DEFAULT_HELPER_SOCKET) {
        return Ok(());
    }
    let status_err = TunHelperClient::status(socket_path).err();
    let Some(helper_src) = find_bundled_helper() else {
        if status_err.as_ref().is_some_and(should_offer_install) {
            bail!("未找到内置 xp-tun-helper，请先运行 scripts/macos/install-tun-helper.sh");
        }
        return Ok(());
    };
    let installed = Path::new(INSTALLED_HELPER_PATH);
    let needs_install = !installed.exists()
        || installed_helper_needs_update(&helper_src, installed)
        || status_err.as_ref().is_some_and(should_offer_install);
    if needs_install {
        let uid = unsafe { libc::geteuid() };
        install_helper_with_admin_prompt(&OsCommandRunner, &helper_src, socket_path, uid)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if TunHelperClient::status(socket_path).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                bail!("TUN helper 已安装但未能连接 {}", socket_path.display());
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
    Ok(())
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

    fn decode_base64(encoded: &str) -> Vec<u8> {
        let val = |b: u8| match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        };
        let bytes = encoded.as_bytes();
        let mut out = Vec::new();
        for chunk in bytes.chunks(4) {
            let a = val(chunk[0]).unwrap();
            let b = val(chunk[1]).unwrap();
            out.push((a << 2) | (b >> 4));
            if chunk[2] != b'=' {
                let c = val(chunk[2]).unwrap();
                out.push(((b & 0x0f) << 4) | (c >> 2));
                if chunk[3] != b'=' {
                    let d = val(chunk[3]).unwrap();
                    out.push(((c & 0x03) << 6) | d);
                }
            }
        }
        out
    }

    #[test]
    fn install_command_uses_atomic_root_dir_mktemp_and_base64_plist() {
        let cmd = build_install_shell_command(
            Path::new("/Applications/XP.app/Contents/MacOS/xp-tun-helper"),
            Path::new("/var/run/xp-tun-helper.sock"),
            501,
        )
        .unwrap();
        assert!(!cmd.contains("/tmp/"), "{cmd}");
        assert!(!cmd.contains("XP_PLIST_EOF"), "{cmd}");
        assert!(cmd.contains("mktemp"));
        assert!(cmd.contains("/Library/LaunchDaemons/.cc.ivanli.xp.tun-helper.plist.XXXXXX"));
        assert!(cmd.contains("/usr/bin/base64 -D"));
        assert!(cmd.contains("/bin/mv -f"));
        assert!(cmd.contains("/Library/PrivilegedHelperTools/cc.ivanli.xp.tun-helper"));
        assert!(cmd.contains("/Library/LaunchDaemons/cc.ivanli.xp.tun-helper.plist"));
        assert!(cmd.contains("launchctl bootstrap system"));
        let b64 = cmd
            .split("/usr/bin/printf '%s' '")
            .nth(1)
            .and_then(|rest| rest.split('\'').next())
            .expect("base64 payload");
        let plist = String::from_utf8(decode_base64(b64)).unwrap();
        assert!(plist.contains("--allowed-uid"));
        assert!(plist.contains("<string>501</string>"));
        assert!(plist.contains("<string>/var/run/xp-tun-helper.sock</string>"));
        assert!(!plist.contains("XP.app/Contents/MacOS/xp-tun-helper</string>"));
    }

    #[test]
    fn rejects_relative_and_control_char_paths_and_escapes_xml() {
        assert!(
            build_install_shell_command(
                Path::new("relative/xp-tun-helper"),
                Path::new("/var/run/xp-tun-helper.sock"),
                501
            )
            .is_err()
        );
        assert!(
            build_install_shell_command(
                Path::new("/Applications/XP.app/xp-tun-helper"),
                Path::new("/var/run/bad\nXP_PLIST_EOF\nid.sock"),
                501
            )
            .is_err()
        );
        assert!(
            build_install_shell_command(
                Path::new("/Applications/bad\rhelper"),
                Path::new("/var/run/xp-tun-helper.sock"),
                501
            )
            .is_err()
        );
        let plist = render_helper_plist(Path::new("/var/run/a&b<c>.sock"), 501).unwrap();
        assert!(plist.contains("/var/run/a&amp;b&lt;c&gt;.sock"), "{plist}");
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
