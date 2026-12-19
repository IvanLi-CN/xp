use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ingress_runtime::IngressRuntime;

use super::{
    ComponentRuntimeStatus, RUNTIME_ROLE_XP_PROXY, RuntimeComponent, RuntimeStatus,
    RuntimeSummaryStatus,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRuntimeSlotComponentStatus {
    pub component: String,
    pub status: RuntimeStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRuntimeHistorySlot {
    pub slot_start: String,
    pub status: RuntimeSummaryStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<NodeRuntimeSlotComponentStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RuntimeSlotSnapshot {
    pub(super) status: RuntimeSummaryStatus,
    pub(super) components: Vec<NodeRuntimeSlotComponentStatus>,
}

pub(super) fn current_slot_components(
    components: &BTreeMap<RuntimeComponent, ComponentRuntimeStatus>,
    ingress_runtime: IngressRuntime,
    ingress_status: RuntimeStatus,
) -> Vec<NodeRuntimeSlotComponentStatus> {
    let mut result = Vec::new();
    for component in [
        RuntimeComponent::Xp,
        RuntimeComponent::Xray,
        RuntimeComponent::Cloudflared,
        RuntimeComponent::Ddns,
    ] {
        let Some(status) = components.get(&component).map(|item| item.status) else {
            continue;
        };
        if status == RuntimeStatus::Disabled {
            continue;
        }
        result.push(NodeRuntimeSlotComponentStatus {
            component: component.as_str().to_string(),
            status,
        });
    }
    if ingress_runtime == IngressRuntime::XpProxy && ingress_status != RuntimeStatus::Disabled {
        let insert_at = usize::from(!result.is_empty());
        result.insert(
            insert_at,
            NodeRuntimeSlotComponentStatus {
                component: RUNTIME_ROLE_XP_PROXY.to_string(),
                status: ingress_status,
            },
        );
    }
    result
}
