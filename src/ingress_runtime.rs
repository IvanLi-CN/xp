//! The node-local ingress runtime selection.
//!
//! XP records which data plane implementation serves this node in
//! `/etc/xp/runtime.json`, written by `xp-ops runtime switch`/`deploy`. Runtime is a
//! node-local fact: it never comes from Raft, and exactly one implementation owns
//! the ingress ports at a time.

use std::{
    env,
    path::{Path, PathBuf},
};

/// Which data plane implementation currently serves this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressRuntime {
    Xray,
    XpProxy,
}

impl IngressRuntime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xray => "xray",
            Self::XpProxy => "xp-proxy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeState {
    Active,
    Switching,
    Failed,
}

/// Reads the selected ingress runtime.
///
/// A node with no runtime state file is a legacy node: `xp-ops deploy` never wrote a
/// selection, so the implicit Xray runtime still owns ingress. A file that exists but
/// cannot be parsed is reported as such instead of being silently reinterpreted.
pub fn selected() -> anyhow::Result<IngressRuntime> {
    let Some((runtime, _)) = read_state()? else {
        return Ok(IngressRuntime::Xray);
    };
    Ok(runtime)
}

/// Whether XP drives the native proxy: the runtime is selected, its activation is not
/// failed, and the native integration is enabled in this process.
pub fn allows_native_proxy() -> bool {
    if !native_enabled() {
        return false;
    }
    matches!(
        read_state(),
        Ok(Some((
            IngressRuntime::XpProxy,
            RuntimeState::Active | RuntimeState::Switching
        )))
    )
}

/// Where the packaged `xp-proxy` service binds its control socket.
///
/// The unit declares `RuntimeDirectory=xp-proxy` and passes this exact path to
/// `--control-socket`; nothing creates `/run/xp`. Publishing or sampling a different
/// default would look exactly like an unreachable proxy.
const DEFAULT_CONTROL_SOCKET: &str = "/run/xp-proxy/xp-proxy.sock";

pub(crate) fn control_socket_path() -> PathBuf {
    env::var_os("XP_NATIVE_PROXY_CONTROL_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONTROL_SOCKET))
}

pub(crate) fn native_enabled() -> bool {
    env::var("XP_NATIVE_PROXY_ENABLED")
        .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes"))
}

fn read_state() -> anyhow::Result<Option<(IngressRuntime, RuntimeState)>> {
    let path = env::var_os("XP_RUNTIME_STATE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/xp/runtime.json"));
    read_state_file(Path::new(&path))
}

fn read_state_file(path: &Path) -> anyhow::Result<Option<(IngressRuntime, RuntimeState)>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => anyhow::bail!("read runtime state {}: {error}", path.display()),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| anyhow::anyhow!("decode runtime state {}: {error}", path.display()))?;
    match parse_state(&value) {
        Some(state) => Ok(Some(state)),
        None => anyhow::bail!(
            "runtime state {} names an unknown runtime or state",
            path.display()
        ),
    }
}

fn parse_state(value: &serde_json::Value) -> Option<(IngressRuntime, RuntimeState)> {
    let runtime = match value.get("runtime").and_then(serde_json::Value::as_str) {
        Some("xray") => IngressRuntime::Xray,
        Some("xp-proxy") => IngressRuntime::XpProxy,
        _ => return None,
    };
    let state = match value.get("state").and_then(serde_json::Value::as_str) {
        Some("active") => RuntimeState::Active,
        Some("switching") => RuntimeState::Switching,
        Some("failed") => RuntimeState::Failed,
        _ => return None,
    };
    Some((runtime, state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_state_is_a_legacy_xray_node() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        assert_eq!(read_state_file(&path).unwrap(), None);
    }

    #[test]
    fn parses_each_declared_runtime_and_state() {
        for (runtime, expected) in [
            ("xray", IngressRuntime::Xray),
            ("xp-proxy", IngressRuntime::XpProxy),
        ] {
            for (state, expected_state) in [
                ("active", RuntimeState::Active),
                ("switching", RuntimeState::Switching),
                ("failed", RuntimeState::Failed),
            ] {
                let value = serde_json::json!({ "runtime": runtime, "state": state });
                assert_eq!(parse_state(&value), Some((expected, expected_state)));
            }
        }
    }

    #[test]
    fn rejects_unknown_runtime_or_state() {
        assert_eq!(
            parse_state(&serde_json::json!({ "runtime": "native", "state": "active" })),
            None
        );
        assert_eq!(
            parse_state(&serde_json::json!({ "runtime": "xp-proxy", "state": "ready" })),
            None
        );
        assert_eq!(parse_state(&serde_json::json!({})), None);
    }

    #[test]
    fn unreadable_state_file_is_an_error_not_a_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        std::fs::write(&path, b"not json").unwrap();
        assert!(read_state_file(&path).is_err());
    }

    /// The packaged `xp-proxy.service` binds `/run/xp-proxy/xp-proxy.sock` and its unit
    /// declares `RuntimeDirectory=xp-proxy`; nothing creates `/run/xp`. A default that
    /// diverges from the unit makes XP publish and sample against a socket that can
    /// never exist, which looks exactly like "the proxy is down".
    #[test]
    fn control_socket_default_matches_the_packaged_unit() {
        let unit = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/ops/systemd/xp-proxy.service"
        ));
        let openrc = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/ops/openrc/xp-proxy"
        ));
        assert_eq!(DEFAULT_CONTROL_SOCKET, "/run/xp-proxy/xp-proxy.sock");
        assert!(unit.contains(format!("--control-socket {DEFAULT_CONTROL_SOCKET}").as_str()));
        assert!(openrc.contains(format!("--control-socket {DEFAULT_CONTROL_SOCKET}").as_str()));
        assert!(unit.contains("RuntimeDirectory=xp-proxy"));
    }
}
