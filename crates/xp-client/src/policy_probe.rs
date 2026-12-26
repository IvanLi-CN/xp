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
    pub fn probe_interval_secs(&self) -> u64 {
        self.groups
            .values()
            .filter(|group| uses_test_url(group.kind))
            .map(|group| group.interval.unwrap_or(30))
            .min()
            .unwrap_or(30)
            .clamp(5, 300)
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
        specs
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
            .collect()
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
