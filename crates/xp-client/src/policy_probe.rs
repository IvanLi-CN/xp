//! Health probe target selection for policy groups.

use super::{CompiledGroups, uses_test_url};
use std::collections::BTreeSet;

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
            .filter(|group| group.url.is_some() && uses_test_url(group.kind))
            .map(|group| group.interval.unwrap_or(30))
            .min()
            .unwrap_or(30)
            .clamp(5, 300)
    }

    pub fn probe_targets(&self) -> Vec<ProbeTarget> {
        let mut seen = BTreeSet::new();
        let mut targets = Vec::new();
        for group in self.groups.values() {
            let Some(url) = group.url.as_deref() else {
                continue;
            };
            if !uses_test_url(group.kind) {
                continue;
            }
            let interval_secs = group.interval.unwrap_or(30).clamp(5, 300);
            let timeout_ms = group.timeout.unwrap_or(5_000).clamp(500, 30_000);
            let mut endpoints = BTreeSet::new();
            self.collect_group(&group.name, &mut BTreeSet::new(), &mut endpoints);
            endpoints.retain(|endpoint_id| !self.unavailable.contains(endpoint_id));
            for endpoint_id in endpoints {
                if seen.insert((
                    endpoint_id.clone(),
                    url.to_owned(),
                    interval_secs,
                    timeout_ms,
                )) {
                    targets.push(ProbeTarget {
                        endpoint_fingerprint: self
                            .endpoint_fingerprints
                            .get(&endpoint_id)
                            .cloned()
                            .unwrap_or_default(),
                        endpoint_id,
                        url: url.to_owned(),
                        interval_secs,
                        timeout_ms,
                    });
                }
            }
        }
        targets
    }
}
