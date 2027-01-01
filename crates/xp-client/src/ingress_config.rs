//! Optional terminal-device ingress and shell preference configuration (ADR 0056, ADR 0057).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
    /// Whether the system proxy inbound port accepts LAN peers.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mixed_listen_allow_lan: bool,
    /// Per-entry local mixed-proxy inbound ports. Empty on older documents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_inbounds: Vec<LocalInboundConfig>,
    /// Whether every local inbound listener accepts LAN peers.
    #[serde(default, skip_serializing_if = "is_false")]
    pub local_inbound_allow_lan: bool,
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
            mixed_listen_allow_lan: false,
            local_inbounds: Vec::new(),
            local_inbound_allow_lan: false,
            disallowed_apps: Vec::new(),
            theme_mode: default_theme_mode(),
            launch_at_login: false,
            close_to_tray: true,
            hide_dock_icon: false,
            low_memory_hard: false,
        }
    }
}

/// One local mixed-proxy inbound configured for a selectable entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInboundConfig {
    pub target: LocalInboundTarget,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// The product entry a local inbound port is bound to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalInboundTarget {
    LandingGroup { name: String },
    AccessPoint { endpoint_id: String, name: String },
}

impl LocalInboundTarget {
    pub fn key(&self) -> String {
        match self {
            Self::LandingGroup { name } => format!("landing:{name}"),
            Self::AccessPoint { endpoint_id, .. } => format!("ap:{endpoint_id}"),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::LandingGroup { name } => name.clone(),
            Self::AccessPoint { name, .. } => name.clone(),
        }
    }
}

impl LocalInboundConfig {
    pub fn key(&self) -> String {
        self.target.key()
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

fn is_false(value: &bool) -> bool {
    !*value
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
    let mut ports = BTreeMap::new();
    ports.insert(
        ingress.mixed_listen.port(),
        "ingress.mixed_listen".to_owned(),
    );
    let mut keys = BTreeSet::new();
    for entry in &ingress.local_inbounds {
        let key = entry.key();
        anyhow::ensure!(
            keys.insert(key.clone()),
            "ingress.local_inbounds contains duplicate entry '{key}'"
        );
        match &entry.target {
            LocalInboundTarget::LandingGroup { name } => anyhow::ensure!(
                !name.trim().is_empty(),
                "ingress.local_inbounds entry '{key}' has an empty landing group name"
            ),
            LocalInboundTarget::AccessPoint { endpoint_id, .. } => anyhow::ensure!(
                !endpoint_id.trim().is_empty(),
                "ingress.local_inbounds entry '{key}' has an empty endpoint id"
            ),
        }
        if let Some(port) = entry.port {
            anyhow::ensure!(port != 0, "ingress.local_inbounds '{key}' port is 0");
            if let Some(owner) = ports.insert(port, key.clone()) {
                anyhow::bail!("ingress.local_inbounds '{key}' port {port} conflicts with {owner}");
            }
        }
        anyhow::ensure!(
            !entry.enabled || entry.port.is_some(),
            "ingress.local_inbounds '{key}' is enabled without a port"
        );
    }
    Ok(())
}
