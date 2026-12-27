use std::collections::BTreeMap;

use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use super::AppState;

pub(super) const STATIC_CONSOLE_CAPABILITY: &str = "web.static-console-v1";

pub(super) fn repository_summary_ready(
    replica: &tokio::sync::Mutex<
        crate::state::history_repository::replica::RepositoryReplicaRuntime,
    >,
) -> bool {
    // History maintenance must not prevent signed membership capability checks. A busy
    // repository conservatively withholds only its optional ready-summary capability.
    replica
        .try_lock()
        .is_ok_and(|runtime| runtime.sequence_summary_blocks_ready())
}

#[derive(Debug, Serialize)]
pub(super) struct ApiCapabilitiesResponse {
    pub(super) release_tag: String,
    pub(super) capabilities: Vec<&'static str>,
    pub(super) fingerprint: BTreeMap<&'static str, Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reverse_mesh: Option<ReverseMeshReadiness>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct ReverseMeshReadiness {
    pub xray_ready: bool,
    pub managed_vless_endpoint: bool,
    #[serde(default)]
    pub reverse_ready: bool,
    #[serde(default)]
    pub health_verified: bool,
}

pub(super) async fn api_capabilities(
    Extension(state): Extension<AppState>,
) -> Json<ApiCapabilitiesResponse> {
    Json(capabilities_response(&state))
}

/// The capability document, with the scrape capability withheld while the surface is disabled.
pub(super) fn capabilities_response(state: &AppState) -> ApiCapabilitiesResponse {
    capabilities_for(state.config.metrics_scrape_token_hash().is_some())
}

fn capabilities_for(metrics_scrape_configured: bool) -> ApiCapabilitiesResponse {
    let mut capabilities = base_capabilities();
    // A node that answers 404 on the scrape surface must not advertise it here either; the signed
    // capability report applies the same rule for target discovery.
    if !metrics_scrape_configured {
        capabilities.retain(|capability| {
            *capability != crate::metrics_publication::METRICS_SCRAPE_CAPABILITY
                && *capability != crate::metrics_publication::HISTORY_METRICS_SCRAPE_CAPABILITY
        });
    }
    let fingerprint = capability_fingerprint();
    ApiCapabilitiesResponse {
        release_tag: format!("v{}", crate::version::VERSION),
        capabilities,
        fingerprint,
        reverse_mesh: None,
    }
}

/// Every capability this build can advertise, independent of live cluster state.
pub(super) fn base_capabilities() -> Vec<&'static str> {
    let mut capabilities = vec![
        STATIC_CONSOLE_CAPABILITY,
        "api.health",
        "api.cluster-info",
        "admin.nodes",
        "admin.history-repositories",
        "admin.repository-history",
        "admin.users",
        "admin.endpoints",
        "admin.service-monitors",
        "admin.service-monitor-observer-policy-v1",
        "admin.service-monitor-draft-tests-v1",
        "admin.service-monitor-draft-tests-same-origin-v1",
        "admin.service-monitor-http-v1",
        "admin.service-monitor-tcp-v1",
        "admin.endpoint-mihomo-smux",
        "admin.endpoint-vless-xhttp",
        "admin.endpoint-vless-xmux-settings-v1",
        "admin.endpoint-hysteria2",
        "admin.endpoint-conditional-update",
        "admin.alerts",
        "admin.resource-monitoring",
        crate::metrics_publication::METRICS_SCRAPE_CAPABILITY,
        crate::metrics_publication::HISTORY_METRICS_SCRAPE_CAPABILITY,
        crate::resource_monitoring::RESOURCE_XP_PROXY_ROLE_CAPABILITY,
        crate::tcp_connection_history::REPOSITORY_CAPABILITY,
        "admin.config",
        "admin.quota-policy",
        "admin.status-events",
        "admin.upgrade",
        "admin.mesh",
        "admin.mesh-transport-reuse",
        "admin.reality-domains",
        "admin.node-probes",
        super::tcp_connection_compact::COMPACT_CAPABILITY,
        "admin.traffic-usage",
        "admin.mihomo-tools",
        "admin.mihomo-subscription-import",
        "admin.mihomo-resource-policy",
        "node.mihomo-resource-private-cidrs-v1",
        "cluster.join.staged-v1",
        "cluster.membership-lifecycle-v1",
        "cluster.stale-learner-retirement-v1",
        "cluster.mesh-gate-v1",
        crate::capability_evidence::VOTER_CAPABILITY_EVIDENCE_CAPABILITY,
    ];
    if crate::reverse_mesh::NATIVE_REVERSE_ENABLED {
        capabilities.extend([
            "admin.mesh-reverse-relay-v1",
            "cluster.mesh-reverse-assignment-v1",
        ]);
    }
    if crate::uptime_runtime::icmp_supported() {
        capabilities.push("admin.service-monitor-icmp-v1");
    }
    if !crate::upgrade_job::is_container_runtime() {
        capabilities.push("ingress.hysteria2-v1");
    }

    capabilities
}

fn capability_fingerprint() -> BTreeMap<&'static str, Vec<&'static str>> {
    let mut fingerprint = BTreeMap::new();
    fingerprint.insert("/api/health", vec!["status"]);
    fingerprint.insert(
        "/api/cluster/info",
        vec![
            "cluster_id",
            "node_id",
            "role",
            "leader_api_base_url",
            "term",
        ],
    );
    fingerprint.insert("/api/admin/nodes", vec!["items"]);
    fingerprint.insert("/api/admin/status/events", vec!["hello", "snapshot"]);
    fingerprint
}

#[cfg(test)]
mod tests {
    use super::{STATIC_CONSOLE_CAPABILITY, capabilities_for};

    #[tokio::test]
    async fn membership_capabilities_remain_available_while_history_is_locked() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = crate::state::history_repository::replica::RepositoryReplicaRuntime::load(
            crate::state::history_storage::HistoryStorage::open(directory.path()),
        )
        .unwrap();
        let replica = tokio::sync::Mutex::new(runtime);
        let held = replica.lock().await;
        assert!(!super::repository_summary_ready(&replica));
        let response = capabilities_for(true);
        assert!(
            response
                .capabilities
                .contains(&"cluster.membership-lifecycle-v1")
        );
        assert!(response.capabilities.contains(&"cluster.join.staged-v1"));
        drop(held);
        assert!(!super::repository_summary_ready(&replica));
    }

    #[tokio::test]
    async fn exposes_stable_capability_ids_and_release_tag() {
        let response = capabilities_for(true);
        assert_eq!(
            response.release_tag,
            format!("v{}", crate::version::VERSION)
        );
        assert!(response.capabilities.contains(&"api.health"));
        assert!(response.capabilities.contains(&STATIC_CONSOLE_CAPABILITY));
        assert!(
            response
                .capabilities
                .contains(&crate::metrics_publication::METRICS_SCRAPE_CAPABILITY)
        );
        assert!(
            response
                .capabilities
                .contains(&crate::metrics_publication::HISTORY_METRICS_SCRAPE_CAPABILITY)
        );
        assert!(
            response
                .capabilities
                .contains(&"admin.endpoint-mihomo-smux")
        );
        assert!(
            response
                .capabilities
                .contains(&"admin.endpoint-vless-xhttp")
        );
        assert!(
            response
                .capabilities
                .contains(&"admin.endpoint-conditional-update")
        );
        assert!(response.capabilities.contains(&"admin.status-events"));
        assert!(
            response
                .capabilities
                .contains(&"admin.mihomo-subscription-import")
        );
        assert!(
            response
                .capabilities
                .contains(&"admin.service-monitor-draft-tests-same-origin-v1")
        );
        assert!(response.capabilities.contains(&"cluster.join.staged-v1"));
        assert!(
            response
                .capabilities
                .contains(&"cluster.membership-lifecycle-v1")
        );
        assert!(response.capabilities.contains(&"cluster.mesh-gate-v1"));
        assert!(
            response
                .capabilities
                .contains(&"cluster.stale-learner-retirement-v1")
        );
        assert!(
            response
                .capabilities
                .contains(&"admin.mesh-transport-reuse")
        );
        assert!(
            !response
                .capabilities
                .contains(&"admin.mesh-reverse-relay-v1")
        );
        assert!(
            !response
                .capabilities
                .contains(&"cluster.mesh-reverse-assignment-v1")
        );
        assert_eq!(response.fingerprint["/api/health"], vec!["status"]);
    }

    #[test]
    fn withholds_the_scrape_capability_while_the_surface_is_disabled() {
        let configured = capabilities_for(true);
        assert!(
            configured
                .capabilities
                .contains(&crate::metrics_publication::METRICS_SCRAPE_CAPABILITY)
        );
        let disabled = capabilities_for(false);
        assert!(
            !disabled
                .capabilities
                .contains(&crate::metrics_publication::METRICS_SCRAPE_CAPABILITY)
        );
        assert!(
            !disabled
                .capabilities
                .contains(&crate::metrics_publication::HISTORY_METRICS_SCRAPE_CAPABILITY)
        );
    }
}
