//! OpenWrt client data plane and management surface.

/// Build version reported by the control endpoint.
pub fn version() -> &'static str {
    option_env!("XP_CLIENT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub mod config;
pub mod control;
pub mod core;
pub mod daemon;
pub mod dispatch;
pub mod dns;
pub mod fetch;
pub mod http;
pub mod metrics;
pub mod netstack;
pub mod packet_io;
pub mod privilege;
pub mod refresh;
pub mod store;
pub mod subscription;
pub mod upgrade;
