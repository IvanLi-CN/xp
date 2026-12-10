use serde::Deserialize;

use crate::resource_monitoring::{RESOURCE_SNAPSHOT_ROLE_SET_INGRESS_RUNTIME, ResourceRole};

#[derive(Debug, Default, Deserialize)]
pub(in crate::http) struct ResourceSeriesQuery {
    pub(super) metric: String,
    pub(super) role: Option<ResourceRole>,
    #[serde(default)]
    role_set: Option<String>,
}

impl ResourceSeriesQuery {
    pub(super) fn extended(&self) -> bool {
        self.role_set.as_deref() == Some(RESOURCE_SNAPSHOT_ROLE_SET_INGRESS_RUNTIME)
    }

    pub(super) fn allows_role(&self, role: ResourceRole) -> bool {
        role != ResourceRole::XpProxy || self.extended()
    }
}

#[derive(Debug, Default, Deserialize)]
pub(in crate::http) struct ResourceSnapshotQuery {
    #[serde(default)]
    role_set: Option<String>,
}

impl ResourceSnapshotQuery {
    pub(super) fn extended(&self) -> bool {
        self.role_set.as_deref() == Some(RESOURCE_SNAPSHOT_ROLE_SET_INGRESS_RUNTIME)
    }
}

#[cfg(test)]
mod tests {
    use super::{ResourceSeriesQuery, ResourceSnapshotQuery};
    use crate::resource_monitoring::ResourceRole;

    #[test]
    fn snapshot_role_set_is_an_explicit_opt_in() {
        assert!(!ResourceSnapshotQuery::default().extended());
        assert!(
            ResourceSnapshotQuery {
                role_set: Some("ingress-runtime-v1".to_string())
            }
            .extended()
        );
        assert!(
            !ResourceSnapshotQuery {
                role_set: Some("unknown".to_string())
            }
            .extended()
        );
    }

    #[test]
    fn series_role_set_is_an_explicit_opt_in() {
        let legacy = ResourceSeriesQuery {
            metric: "cpu_percent".to_string(),
            role: Some(ResourceRole::XpProxy),
            role_set: None,
        };
        assert!(!legacy.extended());
        assert!(!legacy.allows_role(ResourceRole::XpProxy));
        assert!(legacy.allows_role(ResourceRole::Xray));

        let extended = ResourceSeriesQuery {
            role_set: Some("ingress-runtime-v1".to_string()),
            ..legacy
        };
        assert!(extended.extended());
        assert!(extended.allows_role(ResourceRole::XpProxy));
    }
}
