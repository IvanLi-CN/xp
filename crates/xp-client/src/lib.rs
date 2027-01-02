//! OpenWrt client data plane and management surface.

/// Build version reported by the control endpoint.
pub fn version() -> &'static str {
    option_env!("XP_CLIENT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub mod client_log;
pub mod config;
pub mod control;
pub mod core;
pub mod daemon;
mod daemon_util;
pub mod daemon_vlan;
pub mod dispatch;
pub mod dns;
mod dns_codec;
mod dns_plan;
mod dns_upstream;
mod domain_association;
mod fake_ip;
pub mod fetch;
mod fetch_proxy;
pub mod health;
mod hpack_huffman;
pub mod http;
pub mod ingress_config;
pub mod local_proxy;
pub mod metrics;
pub mod netstack;
mod netstack_device;
pub mod packet_io;
pub mod policy_groups;
pub mod privilege;
pub mod profile;
mod projection_blueprint;
pub mod refresh;
pub mod routing;
pub mod runtime;
pub mod session;
pub mod session_view;
mod sniff;
pub mod store;
pub mod subscription;
mod subscription_util;
#[cfg(unix)]
pub mod unix_packet_io;
pub mod upgrade;
pub mod vlan;
pub mod vlan_config;
pub mod vlan_view;

#[cfg(test)]
mod dns_integration_tests;
#[cfg(test)]
mod dns_regression_tests;
#[cfg(test)]
mod e2e_client_tests;
#[cfg(test)]
mod test_support;
