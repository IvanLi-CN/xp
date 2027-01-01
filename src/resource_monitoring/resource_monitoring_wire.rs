use super::*;

impl ResourceSnapshot {
    pub fn validate_wire_shape(&self) -> Result<(), &'static str> {
        if !matches!(self.capture_state.as_str(), "active" | "suspended") {
            return Err("resource_capture_state_invalid");
        }
        let mut roles = BTreeMap::new();
        for runtime in &self.runtimes {
            if !matches!(runtime.state.as_str(), "managed" | "not_managed") {
                return Err("resource_runtime_state_invalid");
            }
            if roles.insert(runtime.role, ()).is_some() {
                return Err("resource_runtime_role_duplicate");
            }
        }
        if roles.contains_key(&ResourceRole::Xray) && roles.contains_key(&ResourceRole::XpProxy) {
            return Err("resource_runtime_role_ambiguous");
        }
        if self.resource_domain == ResourceDomain::Cgroup
            && roles.contains_key(&ResourceRole::XpProxy)
        {
            return Err("resource_runtime_role_invalid_domain");
        }
        Ok(())
    }

    /// Render the pre-xp-proxy shape for consumers that do not opt into the
    /// ingress-runtime role set. The inactive Xray role keeps its legacy
    /// `not_managed` semantics on xp-proxy nodes.
    pub(crate) fn into_legacy_ingress_view(mut self) -> Self {
        let mut replaced = false;
        for runtime in &mut self.runtimes {
            if runtime.role == ResourceRole::XpProxy {
                runtime.role = ResourceRole::Xray;
                runtime.state = "not_managed".to_string();
                runtime.capability = Capability::Unsupported;
                runtime.metrics = super::resource_monitoring_collector::unsupported_runtime(
                    "runtime_not_managed",
                );
                replaced = true;
            }
        }
        if replaced {
            self.capability = self.capability.worst(Capability::Partial);
        }
        self
    }
}

impl ResourceRecentSeries {
    pub fn validate_wire_shape(
        &self,
        expected_metric: &str,
        expected_role: Option<ResourceRole>,
    ) -> Result<(), &'static str> {
        if self.metric != expected_metric || self.role != expected_role {
            return Err("resource_series_identity_mismatch");
        }
        if self.resolution != "15s" {
            return Err("resource_recent_resolution_invalid");
        }
        Ok(())
    }
}

impl ResourceHistoryResponse {
    pub fn validate_wire_shape(
        &self,
        expected_metric: &str,
        expected_role: Option<ResourceRole>,
    ) -> Result<(), &'static str> {
        if self.metric != expected_metric || self.role != expected_role {
            return Err("resource_series_identity_mismatch");
        }
        if !matches!(self.resolution.as_str(), "1m" | "15m" | "1h") {
            return Err("resource_history_resolution_invalid");
        }
        if !matches!(self.quality.as_str(), "complete" | "partial" | "local_only") {
            return Err("resource_history_quality_invalid");
        }
        Ok(())
    }
}
