use super::*;

impl ResourceMonitorHandle {
    /// Closed minute rollups retained for Prometheus replay, oldest first.
    pub async fn recent_rollups(&self, limit: usize) -> Vec<ResourceRollup> {
        let mut rollups = self
            .inner
            .read()
            .await
            .recent_rollups
            .iter()
            .take(limit.min(61))
            .cloned()
            .collect::<Vec<_>>();
        rollups.reverse();
        rollups
    }
}
