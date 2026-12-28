//! Health probe target selection for policy groups.

use super::{CompiledGroups, GroupMember, effective_test_url, uses_test_url};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

pub(super) const DEFAULT_TEST_URL: &str = "http://www.gstatic.com/generate_204";
pub(crate) const DIRECT_PROBE_ID: &str = "__xp_direct__";

#[derive(Debug, Clone, Copy, Default)]
pub struct EndpointHealth {
    pub healthy: bool,
    pub latency_ms: u64,
}

/// Latest probe results keyed by `(endpoint id, test url)`. The core's health task writes;
/// group selection reads on each flow, so a dead member leaves rotation without a config
/// reload. Groups with different test URLs therefore keep independent health state.
#[derive(Debug, Default)]
pub struct HealthRegistry {
    endpoints: Mutex<BTreeMap<String, BTreeMap<String, EndpointHealth>>>,
}

impl HealthRegistry {
    pub fn record(&self, endpoint_id: &str, url: &str, healthy: bool, latency_ms: u64) {
        self.endpoints
            .lock()
            .expect("health registry")
            .entry(endpoint_id.to_owned())
            .or_default()
            .insert(
                url.to_owned(),
                EndpointHealth {
                    healthy,
                    latency_ms,
                },
            );
    }

    pub fn endpoint(&self, endpoint_id: &str, url: Option<&str>) -> Option<EndpointHealth> {
        let url = url?;
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)?
            .get(url)
            .copied()
    }

    pub fn is_known_healthy(&self, endpoint_id: &str) -> bool {
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)
            .is_some_and(|records| records.values().any(|health| health.healthy))
    }

    pub fn is_known_unhealthy(&self, endpoint_id: &str) -> bool {
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)
            .is_some_and(|records| {
                !records.is_empty() && records.values().all(|health| !health.healthy)
            })
    }

    pub fn any_healthy_latency(&self, endpoint_id: &str) -> Option<u64> {
        let guard = self.endpoints.lock().expect("health registry");
        let records = guard.get(endpoint_id)?;
        for preferred in ["https://www.gstatic.com/generate_204", DEFAULT_TEST_URL] {
            if let Some(health) = records.get(preferred)
                && health.healthy
            {
                return Some(health.latency_ms);
            }
        }
        records
            .values()
            .filter(|health| health.healthy)
            .map(|health| health.latency_ms)
            .min()
    }

    /// Copies health records for endpoints whose server/transport identity is unchanged.
    pub fn filtered(&self, changed: &BTreeSet<String>) -> Self {
        let endpoints = self
            .endpoints
            .lock()
            .expect("health registry")
            .iter()
            .filter(|(endpoint_id, _)| !changed.contains(*endpoint_id))
            .map(|(endpoint_id, records)| (endpoint_id.clone(), records.clone()))
            .collect();
        Self {
            endpoints: Mutex::new(endpoints),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub endpoint_id: String,
    pub endpoint_fingerprint: String,
    pub url: String,
    pub interval_secs: u64,
    pub timeout_ms: u64,
}

impl CompiledGroups {
    /// Picks the active endpoint of the primary Mihomo entry group for `Rule`-mode DNS.
    pub fn preferred_rule_dns_endpoint<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
    ) -> Option<String> {
        let is_primary = |name: &str| {
            name != "GLOBAL" && (name.contains("节点选择") || name.eq_ignore_ascii_case("PROXY"))
        };
        let is_fallback = |name: &str| {
            name != "GLOBAL" && (name.contains("漏网之鱼") || name.eq_ignore_ascii_case("FINAL"))
        };
        let mut first_candidate: Option<String> = None;
        for predicate in [
            is_primary as fn(&str) -> bool,
            is_fallback as fn(&str) -> bool,
        ] {
            for name in self.groups.keys() {
                if !predicate(name) {
                    continue;
                }
                if let crate::routing::ResolvedTarget::Endpoint(id) =
                    self.resolve_target_readonly(&crate::routing::PolicyTarget::Group(name.clone()))
                    && pools.contains_key(&id)
                {
                    if !self.health.is_known_unhealthy(&id) {
                        return Some(id);
                    }
                    if first_candidate.is_none() {
                        first_candidate = Some(id);
                    }
                }
            }
        }
        let mut keys: Vec<&String> = pools.keys().collect();
        keys.sort();
        if let Some(id) = keys.into_iter().find(|id| self.health.is_known_healthy(id)) {
            return Some(id.clone());
        }
        first_candidate
    }

    /// Picks a backup endpoint for `Rule`-mode DNS when `exclude_id` fails to connect.
    pub fn backup_rule_dns_endpoint<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
        exclude_id: &str,
    ) -> Option<String> {
        if let Some(id) = self
            .preferred_rule_dns_endpoint(pools)
            .filter(|id| id != exclude_id)
        {
            return Some(id);
        }
        let mut candidates: Vec<&String> = pools
            .keys()
            .filter(|id| id.as_str() != exclude_id)
            .collect();
        candidates.sort();
        candidates
            .iter()
            .copied()
            .find(|id| self.health.is_known_healthy(id))
            .or_else(|| {
                candidates
                    .iter()
                    .copied()
                    .find(|id| !self.health.is_known_unhealthy(id))
            })
            .cloned()
    }

    pub fn probe_interval_secs(&self) -> u64 {
        self.groups
            .values()
            .filter(|group| uses_test_url(group.kind))
            .map(|group| group.interval.unwrap_or(30))
            .min()
            .unwrap_or(30)
            .clamp(5, 300)
    }

    /// Returns concrete endpoints explicitly pinned by non-GLOBAL `Select` groups.
    pub fn active_selected_endpoints(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for group in self.groups.values() {
            if group.kind != super::GroupType::Select
                || group.name == "GLOBAL"
                || group.selected.is_none()
            {
                continue;
            }
            let mut visited = BTreeSet::new();
            self.collect_selected_endpoint(&group.name, &mut visited, &mut out);
        }
        out
    }

    fn collect_selected_endpoint(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        if !visited.insert(name.to_owned()) {
            return;
        }
        if let Some(group) = self.groups.get(name)
            && group.kind == super::GroupType::Select
            && let Some(member) = self.choose_member_inner(group, None, visited, false)
        {
            match member {
                GroupMember::Endpoint(id) => {
                    out.insert(id);
                }
                GroupMember::Group(child) => {
                    self.collect_selected_endpoint(&child, visited, out);
                }
                GroupMember::Direct | GroupMember::Proxy | GroupMember::Reject => {}
            }
        }
        visited.remove(name);
    }

    pub fn probe_targets(&self) -> Vec<ProbeTarget> {
        let mut specs: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
        for group in self.groups.values() {
            if !uses_test_url(group.kind) {
                continue;
            }
            let Some(url) = effective_test_url(group, None) else {
                continue;
            };
            let interval_secs = group.interval.unwrap_or(30).clamp(5, 300);
            let timeout_ms = group.timeout.unwrap_or(5_000).clamp(500, 30_000);
            let mut members = BTreeSet::new();
            self.collect_probe_members(&group.name, &mut BTreeSet::new(), &mut members);
            members.retain(|id| id == DIRECT_PROBE_ID || !self.unavailable.contains(id));
            for endpoint_id in members {
                specs
                    .entry((endpoint_id, url.to_owned()))
                    .and_modify(|(interval, timeout)| {
                        *interval = (*interval).min(interval_secs);
                        *timeout = (*timeout).max(timeout_ms);
                    })
                    .or_insert((interval_secs, timeout_ms));
            }
        }
        let priority = self.active_selected_endpoints();
        let mut targets: Vec<ProbeTarget> = specs
            .into_iter()
            .map(
                |((endpoint_id, url), (interval_secs, timeout_ms))| ProbeTarget {
                    endpoint_fingerprint: self
                        .endpoint_fingerprints
                        .get(&endpoint_id)
                        .cloned()
                        .unwrap_or_default(),
                    endpoint_id,
                    url,
                    interval_secs,
                    timeout_ms,
                },
            )
            .collect();
        targets.sort_by(|a, b| {
            let rank = |id: &str| {
                if priority.contains(id) {
                    0u8
                } else if id == DIRECT_PROBE_ID {
                    2u8
                } else {
                    1u8
                }
            };
            rank(&a.endpoint_id)
                .cmp(&rank(&b.endpoint_id))
                .then_with(|| a.endpoint_id.cmp(&b.endpoint_id))
                .then_with(|| a.url.cmp(&b.url))
        });
        targets
    }

    fn collect_probe_members(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        if !visited.insert(name.to_owned()) {
            return;
        }
        let Some(group) = self.groups.get(name) else {
            return;
        };
        for member in &group.members {
            match member {
                GroupMember::Direct => {
                    out.insert(DIRECT_PROBE_ID.to_owned());
                }
                GroupMember::Endpoint(id) => {
                    out.insert(id.clone());
                }
                GroupMember::Group(child) => self.collect_probe_members(child, visited, out),
                GroupMember::Proxy | GroupMember::Reject => {}
            }
        }
        visited.remove(name);
    }
}
