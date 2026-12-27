//! Current-snapshot accessors for the resource monitor handle.
//!
//! They live beside the module rather than in it because that file sits at its source-line budget.

use super::*;

impl ResourceMonitorHandle {
    pub(super) fn build_with_state_and_runtime_targets(
        data_dir: &Path,
        node_id: String,
        state_store: Option<Arc<tokio::sync::Mutex<crate::state::JsonSnapshotStore>>>,
        runtime_targets: ManagedRuntimeTargets,
    ) -> Self {
        let store = ResourceStore::open(data_dir).unwrap_or_else(|error| {
            warn!(error = %error, "resource store unavailable; using memory-only monitoring");
            ResourceStore::memory()
        });
        let mut active_alerts = store.alerts().unwrap_or_default();
        let now_bucket = chrono::Utc::now().timestamp().div_euclid(60) * 60;
        refresh_active_alert_timestamps(&mut active_alerts, now_bucket);
        let recent_rollups = store
            .recent_rollups(RECENT_ROLLUP_CAPACITY)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let alert_progress = active_alerts
            .iter()
            .map(|alert| {
                (
                    alert.metric.clone(),
                    AlertProgress {
                        severity: Some(alert.severity.clone()),
                        streak_minutes: 1,
                    },
                )
            })
            .collect();
        Self {
            inner: Arc::new(RwLock::new(ResourceState {
                node_id: node_id.clone(),
                reader: LinuxResourceReader::with_runtime_targets(
                    data_dir.to_path_buf(),
                    runtime_targets,
                ),
                collector: CollectorState::default(),
                samples: VecDeque::with_capacity(MAX_SAMPLES),
                current: None,
                rollup: RollupAccumulator::new(),
                recent_rollups,
                alert_progress,
                active_alerts,
                pending_gap: None,
            })),
            store: Arc::new(StdMutex::new(store)),
            state_store,
        }
    }

    #[cfg(test)]
    pub(crate) fn start_without_worker(
        data_dir: &Path,
        node_id: String,
        state_store: Option<Arc<tokio::sync::Mutex<crate::state::JsonSnapshotStore>>>,
        runtime_targets: ManagedRuntimeTargets,
    ) -> Self {
        Self::build_with_state_and_runtime_targets(data_dir, node_id, state_store, runtime_targets)
    }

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
