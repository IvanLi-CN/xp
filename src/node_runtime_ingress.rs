use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use xp_proxy_core::control::GenerationState;

use crate::{ingress_runtime::IngressRuntime, native_proxy_supervisor};

use super::{ComponentRuntimeStatus, RuntimeStatus};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressRuntimeSnapshot {
    pub runtime: String,
    pub status: RuntimeStatus,
    pub last_ok_at: Option<String>,
    pub last_fail_at: Option<String>,
    pub down_since: Option<String>,
    pub consecutive_failures: u32,
    pub generation: Option<u64>,
    pub generation_state: Option<String>,
    pub last_error: Option<String>,
}

impl IngressRuntimeSnapshot {
    pub(super) fn new(runtime: IngressRuntime) -> Self {
        Self {
            runtime: runtime.as_str().to_string(),
            status: RuntimeStatus::Unknown,
            last_ok_at: None,
            last_fail_at: None,
            down_since: None,
            consecutive_failures: 0,
            generation: None,
            generation_state: None,
            last_error: None,
        }
    }

    pub(super) fn from_component(
        runtime: IngressRuntime,
        component: &ComponentRuntimeStatus,
    ) -> Self {
        Self {
            runtime: runtime.as_str().to_string(),
            status: component.status,
            last_ok_at: component.last_ok_at.clone(),
            last_fail_at: component.last_fail_at.clone(),
            down_since: component.down_since.clone(),
            consecutive_failures: component.consecutive_failures,
            generation: None,
            generation_state: None,
            last_error: component.last_error.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NativeProxyHealthSnapshot {
    pub status: RuntimeStatus,
    pub last_ok_at: Option<DateTime<Utc>>,
    pub last_fail_at: Option<DateTime<Utc>>,
    pub down_since: Option<DateTime<Utc>>,
    pub consecutive_failures: u32,
    pub generation: Option<u64>,
    pub generation_state: Option<String>,
    pub last_error: Option<String>,
}

impl Default for NativeProxyHealthSnapshot {
    fn default() -> Self {
        Self {
            status: RuntimeStatus::Unknown,
            last_ok_at: None,
            last_fail_at: None,
            down_since: None,
            consecutive_failures: 0,
            generation: None,
            generation_state: None,
            last_error: None,
        }
    }
}

#[derive(Default)]
pub(super) struct NativeProxyProbe {
    snapshot: NativeProxyHealthSnapshot,
}

impl NativeProxyProbe {
    pub(super) async fn observe(
        &mut self,
        socket: &std::path::Path,
        fails_before_down: u32,
        now: DateTime<Utc>,
    ) -> NativeProxyHealthSnapshot {
        match native_proxy_supervisor::probe_status(socket).await {
            Ok(response) => {
                let mut status = match response.state {
                    GenerationState::Active | GenerationState::Ready => RuntimeStatus::Up,
                    GenerationState::Preparing
                    | GenerationState::Validating
                    | GenerationState::Starting
                    | GenerationState::Draining
                    | GenerationState::Idle => RuntimeStatus::Degraded,
                    GenerationState::Stopped
                    | GenerationState::Rejected
                    | GenerationState::Failed
                    | GenerationState::RollbackRequired => RuntimeStatus::Down,
                };
                if response.error.is_some() && status == RuntimeStatus::Up {
                    status = RuntimeStatus::Degraded;
                }
                self.snapshot.status = status;
                self.snapshot.consecutive_failures = 0;
                self.snapshot.last_error = response.error.clone();
                self.snapshot.generation = Some(response.generation);
                self.snapshot.generation_state = Some(generation_state_name(response.state).into());
                if status == RuntimeStatus::Down {
                    self.snapshot.last_fail_at = Some(now);
                    self.snapshot.down_since.get_or_insert(now);
                } else {
                    self.snapshot.last_ok_at = Some(now);
                    self.snapshot.down_since = None;
                }
            }
            Err(error) => {
                self.snapshot.last_fail_at = Some(now);
                self.snapshot.consecutive_failures =
                    self.snapshot.consecutive_failures.saturating_add(1);
                self.snapshot.last_error = Some(error.to_string());
                self.snapshot.generation = None;
                self.snapshot.generation_state = None;
                if self.snapshot.consecutive_failures >= fails_before_down {
                    self.snapshot.status = RuntimeStatus::Down;
                    self.snapshot.down_since.get_or_insert(now);
                }
            }
        }
        self.snapshot.clone()
    }
}

pub(super) fn disable_component_status(component: &mut ComponentRuntimeStatus) -> bool {
    let next = ComponentRuntimeStatus {
        component: component.component,
        status: RuntimeStatus::Disabled,
        last_ok_at: None,
        last_fail_at: None,
        down_since: None,
        consecutive_failures: 0,
        recoveries_observed: 0,
        restart_attempts: 0,
        last_restart_at: None,
        last_restart_fail_at: None,
        last_sync_at: None,
        current_ipv4: None,
        current_ipv6: None,
        fast_mode_until: None,
        last_error: None,
    };
    if *component == next {
        false
    } else {
        *component = next;
        true
    }
}

pub(super) fn persisted_ingress_changed(
    previous: &IngressRuntimeSnapshot,
    next: &IngressRuntimeSnapshot,
) -> bool {
    previous.runtime != next.runtime
        || previous.status != next.status
        || previous.last_fail_at != next.last_fail_at
        || previous.down_since != next.down_since
        || previous.consecutive_failures != next.consecutive_failures
        || previous.generation != next.generation
        || previous.generation_state != next.generation_state
        || previous.last_error != next.last_error
}

fn generation_state_name(state: GenerationState) -> &'static str {
    match state {
        GenerationState::Idle => "idle",
        GenerationState::Preparing => "preparing",
        GenerationState::Validating => "validating",
        GenerationState::Starting => "starting",
        GenerationState::Ready => "ready",
        GenerationState::Active => "active",
        GenerationState::Draining => "draining",
        GenerationState::Stopped => "stopped",
        GenerationState::Rejected => "rejected",
        GenerationState::Failed => "failed",
        GenerationState::RollbackRequired => "rollback_required",
    }
}
