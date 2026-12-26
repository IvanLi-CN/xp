use super::*;

impl ResourceMonitorHandle {
    /// Closed minute rollups retained for Prometheus replay, oldest first. One extra bucket is
    /// kept so replay can detect and mark overflow before dropping to its 61-bucket window.
    pub async fn recent_rollups(&self, limit: usize) -> Vec<ResourceRollup> {
        let mut rollups = self
            .inner
            .read()
            .await
            .recent_rollups
            .iter()
            .take(limit.min(super::RECENT_ROLLUP_CAPACITY))
            .cloned()
            .collect::<Vec<_>>();
        rollups.reverse();
        rollups
    }
}
