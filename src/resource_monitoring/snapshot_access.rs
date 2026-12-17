//! Current-snapshot accessors for the resource monitor handle.
//!
//! They live beside the module rather than in it because that file sits at its source-line budget.

use super::{ResourceMonitorHandle, ResourceSnapshot, unsupported_snapshot};

impl ResourceMonitorHandle {
    pub async fn current(&self) -> ResourceSnapshot {
        let state = self.inner.read().await;
        state
            .current
            .clone()
            .unwrap_or_else(|| unsupported_snapshot(&state.node_id))
    }

    /// The current sample, or `None` while the node has not sampled yet.
    ///
    /// Metrics publication uses this instead of `current` so a node without a sample publishes no
    /// measurement family at all, rather than a synthesized unsupported one.
    pub async fn latest(&self) -> Option<ResourceSnapshot> {
        self.inner.read().await.current.clone()
    }
}
