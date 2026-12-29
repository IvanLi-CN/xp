//! Optional terminal-device ingress and shell preference configuration (ADR 0056, ADR 0057).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// How an endpoint device steers local traffic into the data plane (ADR 0057).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClientIngressMode {
    #[default]
    SystemProxy,
    Tun,
}

/// Optional terminal-device settings stored without breaking router `schema_version: 1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientIngressConfig {
    #[serde(default)]
    pub mode: ClientIngressMode,
    #[serde(default = "default_mixed_listen")]
    pub mixed_listen: SocketAddr,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_apps: Vec<String>,
    #[serde(default = "default_theme_mode")]
    pub theme_mode: String,
    #[serde(default)]
    pub launch_at_login: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub hide_dock_icon: bool,
    #[serde(default)]
    pub low_memory_hard: bool,
}

impl Default for ClientIngressConfig {
    fn default() -> Self {
        Self {
            mode: ClientIngressMode::SystemProxy,
            mixed_listen: default_mixed_listen(),
            disallowed_apps: Vec::new(),
            theme_mode: default_theme_mode(),
            launch_at_login: false,
            close_to_tray: true,
            hide_dock_icon: false,
            low_memory_hard: false,
        }
    }
}

fn default_mixed_listen() -> SocketAddr {
    "127.0.0.1:7890".parse().expect("default mixed listen")
}

fn default_theme_mode() -> String {
    "auto".to_owned()
}

fn default_true() -> bool {
    true
}

/// Validates optional desktop/mobile shell settings before persistence or activation.
pub(crate) fn validate_ingress_config(ingress: &ClientIngressConfig) -> Result<()> {
    anyhow::ensure!(
        ingress.mixed_listen.ip().is_loopback(),
        "ingress.mixed_listen {} must be a loopback address",
        ingress.mixed_listen
    );
    anyhow::ensure!(
        ingress.mixed_listen.port() != 0,
        "ingress.mixed_listen port is 0"
    );
    anyhow::ensure!(
        matches!(ingress.theme_mode.as_str(), "auto" | "light" | "dark"),
        "ingress.theme_mode '{}' must be auto, light, or dark",
        ingress.theme_mode
    );
    for app in &ingress.disallowed_apps {
        anyhow::ensure!(
            !app.trim().is_empty(),
            "ingress.disallowed_apps contains an empty entry"
        );
    }
    Ok(())
}
