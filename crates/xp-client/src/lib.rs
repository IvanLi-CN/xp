//! OpenWrt client data plane and management surface.

/// Build version reported by the control endpoint.
pub fn version() -> &'static str {
    option_env!("XP_CLIENT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub mod config;
pub mod control;
pub mod core;
pub mod daemon;
mod daemon_util;
pub mod dispatch;
pub mod dns;
mod domain_association;
pub mod fetch;
pub mod health;
pub mod http;
pub mod local_proxy;
pub mod metrics;
pub mod netstack;
pub mod packet_io;
pub mod policy_groups;
pub mod privilege;
pub mod profile;
pub mod refresh;
pub mod routing;
pub mod runtime;
pub mod store;
pub mod subscription;
mod subscription_util;
pub mod upgrade;
