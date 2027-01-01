pub mod admin_token;
pub mod capability_evidence;
pub mod cloudflared_supervisor;
pub mod cluster_identity;
pub mod cluster_metadata;
pub mod config;
pub mod control_plane_mesh;
pub mod credentials;
pub mod cycle;
pub mod ddns;
pub mod domain;
pub mod endpoint_probe;

pub(crate) mod history_buffer;
pub mod http;
pub mod id;
pub mod inbound_ip_usage;
pub mod ingress_runtime;
pub mod internal_auth;
pub mod internal_auth_epoch;
pub mod internal_idempotency;
pub mod ip_geo_db;
pub mod join_admission;
pub mod join_coordinator;
pub mod join_session;
pub(crate) mod local_state;
pub mod login_token;
pub mod managed_default_endpoints;
mod mesh_gate_body;
pub mod mesh_telemetry;
pub mod metrics_publication;
pub mod mihomo_import;
pub mod mihomo_policy;
pub mod mihomo_redact;
pub mod mihomo_resources;
pub mod native_proxy_supervisor;
pub mod node_egress_probe;
pub mod node_history;
pub mod node_runtime;
mod openrc_process;
pub mod ops;
pub mod protocol;
pub mod public_card_metrics;
pub mod public_ip_probe;
pub mod quota;
pub mod quota_policy;
pub mod raft;
mod raft_membership_cleanup;
pub mod raft_membership_guard;
#[cfg(test)]
mod raft_membership_guard_invariant_tests;
#[cfg(test)]
mod raft_membership_guard_tests;
pub mod reconcile;
pub mod resource_monitoring;
pub mod reverse_mesh;
pub mod reverse_mesh_runtime;
pub mod reverse_relay;
pub(crate) mod sqlite_maintenance;
pub(crate) mod sqlite_write_probe;
pub mod state;
mod state_join_command;
pub mod subscription;
pub mod tcp_connection_history;
pub mod tcp_connection_usage;
pub mod traffic_source;
pub mod upgrade_job;
pub mod uptime_monitor;
pub mod uptime_runtime;
pub mod version;
pub mod vlan_candidates;
pub mod vless_https_canary;
pub mod xray;
pub mod xray_supervisor;

#[cfg(test)]
#[ctor::ctor]
fn install_test_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
