//! Client configuration document (ADR 0051).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::Path;
use xp_transport::{DialOptions, Hysteria2Spec, Pool, RealitySpec, Ss2022Spec, TransportSpec};

/// One complete client configuration. Only the daemon writes this file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub wan_iface: Option<String>,
    pub tun: TunConfig,
    pub limits: LimitsConfig,
    pub dns: DnsConfig,
    pub server: ServerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunConfig {
    pub name: String,
    pub mtu: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    pub max_connections: usize,
    pub tcp_buffer_kib: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DnsConfig {
    pub upstream: String,
    pub cache_entries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub address: String,
    pub transport: TransportConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportConfig {
    Reality {
        server_name: String,
        server_public_key: String,
        private_key: String,
        short_id: String,
        #[serde(default = "default_path")]
        path: String,
        uuid: String,
    },
    Ss2022 {
        server_psk: String,
        user_psk: String,
    },
    Hysteria2 {
        server_name: String,
        auth: String,
        #[serde(default)]
        cert_pin_sha256: Option<String>,
        #[serde(default)]
        obfs_password: Option<String>,
        #[serde(default)]
        allow_insecure: bool,
    },
}

fn default_path() -> String {
    "/".into()
}

impl ClientConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let config: Self =
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        if config.schema_version != 1 {
            anyhow::bail!(
                "unsupported schema_version {} (expected 1)",
                config.schema_version
            );
        }
        Ok(config)
    }
}

/// Resolves the configured server address. A literal socket address is used as is.
pub async fn resolve_address(address: &str) -> Result<SocketAddr> {
    if let Ok(addr) = address.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let mut resolved = tokio::net::lookup_host(address)
        .await
        .with_context(|| format!("resolve {address}"))?;
    resolved
        .next()
        .with_context(|| format!("no address for {address}"))
}

/// Builds the outbound pool for the configured transport.
pub fn build_pool(config: &ClientConfig, remote: SocketAddr) -> Result<Pool> {
    let spec = match &config.server.transport {
        TransportConfig::Reality {
            server_name,
            server_public_key,
            private_key,
            short_id,
            path,
            uuid,
        } => TransportSpec::Reality(Box::new(RealitySpec {
            remote,
            server_name: server_name.clone(),
            server_public_key: server_public_key.clone(),
            private_key: private_key.clone(),
            short_id: short_id.clone(),
            path: path.clone(),
            uuid: uuid.parse().context("reality uuid")?,
            xmux: xp_transport::XmuxSettings::default(),
        })),
        TransportConfig::Ss2022 {
            server_psk,
            user_psk,
        } => TransportSpec::Ss2022(Ss2022Spec {
            remote,
            server_psk: server_psk.clone(),
            user_psk: user_psk.clone(),
        }),
        TransportConfig::Hysteria2 {
            server_name,
            auth,
            cert_pin_sha256,
            obfs_password,
            allow_insecure,
        } => TransportSpec::Hysteria2(Hysteria2Spec {
            remote,
            server_name: server_name.clone(),
            auth: auth.clone(),
            cert_pin_sha256: cert_pin_sha256.clone(),
            obfs_password: obfs_password.clone(),
            allow_insecure: *allow_insecure,
        }),
    };
    let options = DialOptions {
        bind_iface: config.wan_iface.clone(),
    };
    Pool::new(spec, options).map_err(|error| anyhow::anyhow!("{error}"))
}
