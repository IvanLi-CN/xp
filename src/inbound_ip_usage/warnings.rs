//! Availability warnings for Inbound IP Usage.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundIpUsageWarning {
    pub code: String,
    pub message: String,
}

pub fn build_warnings(online_stats_unavailable: bool) -> Vec<InboundIpUsageWarning> {
    let mut warnings = Vec::new();
    if online_stats_unavailable {
        warnings.push(InboundIpUsageWarning {
            code: "online_stats_unavailable".to_string(),
            message: "Online IP stats are unavailable on this node's ingress runtime; \
                      inbound IP usage is not being sampled."
                .to_string(),
        });
    }
    warnings
}
