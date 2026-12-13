//! Fixed-target outbound listeners built on the shared transport pool.

use anyhow::Result;
use serde::Deserialize;
use std::sync::Arc;
use tokio::net::TcpListener;
use xp_transport::{DialOptions, Hysteria2Spec, Pool, RealitySpec, Target, TransportSpec};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Hysteria2OutboundConfig {
    listen: std::net::SocketAddr,
    remote: std::net::SocketAddr,
    server_name: String,
    auth: String,
    #[serde(default)]
    cert_pin_sha256: Option<String>,
    #[serde(default)]
    obfs_password: Option<String>,
    #[serde(default)]
    allow_insecure: bool,
    destination_host: String,
    destination_port: u16,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OutboundConfig {
    listen: std::net::SocketAddr,
    remote: std::net::SocketAddr,
    server_name: String,
    server_public_key: String,
    short_id: String,
    private_key: String,
    path: String,
    uuid: uuid::Uuid,
    destination_host: String,
    destination_port: u16,
    #[serde(default)]
    xmux: xp_proxy_core::XmuxSettings,
}

pub(crate) async fn run_outbound(config: OutboundConfig) -> Result<()> {
    let listener = crate::listen::bind(config.listen)?;
    let target = Target::new(config.destination_host.clone(), config.destination_port);
    let pool = Arc::new(Pool::new(
        TransportSpec::Reality(Box::new(RealitySpec {
            remote: config.remote,
            server_name: config.server_name,
            server_public_key: config.server_public_key,
            private_key: config.private_key,
            short_id: config.short_id,
            path: config.path,
            uuid: config.uuid,
            xmux: config.xmux,
        })),
        DialOptions::default(),
    )?);
    serve_fixed_target(listener, pool, target, "native outbound").await
}

pub(crate) async fn run_hysteria2(config: Hysteria2OutboundConfig) -> Result<()> {
    let listener = crate::listen::bind(config.listen)?;
    let target = Target::new(config.destination_host, config.destination_port);
    let pool = Arc::new(Pool::new(
        TransportSpec::Hysteria2(Hysteria2Spec {
            remote: config.remote,
            server_name: config.server_name,
            auth: config.auth,
            cert_pin_sha256: config.cert_pin_sha256,
            obfs_password: config.obfs_password,
            allow_insecure: config.allow_insecure,
        }),
        DialOptions::default(),
    )?);
    serve_fixed_target(listener, pool, target, "hysteria2 outbound").await
}

/// Runs one fixed-target listener, keeping `xp-proxy --outbound-config` behavior unchanged.
async fn serve_fixed_target(
    listener: TcpListener,
    pool: Arc<Pool>,
    target: Target,
    label: &'static str,
) -> Result<()> {
    loop {
        let (local, _) = listener.accept().await?;
        local.set_nodelay(true)?;
        let pool = pool.clone();
        let target = target.clone();
        tokio::spawn(async move {
            if let Err(error) = pool.relay(local, &target).await {
                eprintln!("{label} connection failed: {error}");
            }
        });
    }
}
