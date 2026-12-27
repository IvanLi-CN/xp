use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Timelike as _, Utc};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{RwLock, broadcast},
    time::MissedTickBehavior,
};
use tracing::warn;

#[path = "node_runtime_ingress.rs"]
mod ingress;
#[path = "node_runtime_slots.rs"]
mod slots;

pub use ingress::{IngressRuntimeSnapshot, NativeProxyHealthSnapshot};
use ingress::{NativeProxyProbe, disable_component_status, persisted_ingress_changed};
pub use slots::{NodeRuntimeHistorySlot, NodeRuntimeSlotComponentStatus};
use slots::{RuntimeSlotSnapshot, current_slot_components};

use crate::{
    cloudflared_supervisor::{
        CloudflaredHealthHandle, CloudflaredHealthSnapshot, CloudflaredStatus,
    },
    config::Config,
    ddns::{DdnsHealthHandle, DdnsStatus, DdnsStatusSnapshot},
    id::new_ulid_string,
    ingress_runtime::IngressRuntime,
    xray_supervisor::{XrayHealthHandle, XrayHealthSnapshot, XrayStatus},
};

const RUNTIME_SCHEMA_VERSION: u32 = 1;
const SLOT_WINDOW: usize = 7 * 24 * 2; // 7 days, 30 minutes per slot
const EVENT_WINDOW_DAYS: i64 = 7;
const MAX_EVENTS: usize = 2_000;
pub const RUNTIME_ROLE_XP_PROXY: &str = "xp_proxy";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeComponent {
    Xp,
    Xray,
    Cloudflared,
    Ddns,
}

impl RuntimeComponent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xp => "xp",
            Self::Xray => "xray",
            Self::Cloudflared => "cloudflared",
            Self::Ddns => "ddns",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStatus {
    Disabled,
    Up,
    Degraded,
    Down,
    Unknown,
}

impl RuntimeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Up => "up",
            Self::Degraded => "degraded",
            Self::Down => "down",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSummaryStatus {
    Up,
    Degraded,
    Down,
    Unknown,
}

impl RuntimeSummaryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Degraded => "degraded",
            Self::Down => "down",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeRuntimeEventKind {
    StatusChanged,
    RestartRequested,
    RestartSucceeded,
    RestartFailed,
}

impl NodeRuntimeEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StatusChanged => "status_changed",
            Self::RestartRequested => "restart_requested",
            Self::RestartSucceeded => "restart_succeeded",
            Self::RestartFailed => "restart_failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeRuntimeSummary {
    pub status: RuntimeSummaryStatus,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentRuntimeStatus {
    pub component: RuntimeComponent,
    pub status: RuntimeStatus,
    pub last_ok_at: Option<String>,
    pub last_fail_at: Option<String>,
    pub down_since: Option<String>,
    pub consecutive_failures: u32,
    pub recoveries_observed: u64,
    pub restart_attempts: u64,
    pub last_restart_at: Option<String>,
    pub last_restart_fail_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_ipv4: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_ipv6: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_mode_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeRuntimeEvent {
    pub event_id: String,
    pub occurred_at: String,
    pub component: RuntimeComponent,
    pub kind: NodeRuntimeEventKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_status: Option<RuntimeStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_status: Option<RuntimeStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalNodeRuntimeSnapshot {
    pub node_id: String,
    pub summary: NodeRuntimeSummary,
    pub components: Vec<ComponentRuntimeStatus>,
    pub ingress_runtime: Option<IngressRuntimeSnapshot>,
    pub recent_slots: Vec<NodeRuntimeHistorySlot>,
    pub events: Vec<NodeRuntimeEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRuntime {
    schema_version: u32,
    node_id: String,
    components: Vec<ComponentRuntimeStatus>,
    #[serde(default)]
    ingress_runtime: Option<IngressRuntimeSnapshot>,
    slots: Vec<NodeRuntimeHistorySlot>,
    events: Vec<NodeRuntimeEvent>,
}

#[derive(Debug, Clone)]
struct NodeRuntimeState {
    node_id: String,
    summary: NodeRuntimeSummary,
    components: BTreeMap<RuntimeComponent, ComponentRuntimeStatus>,
    ingress_runtime: IngressRuntime,
    ingress_status: IngressRuntimeSnapshot,
    slot_statuses: BTreeMap<String, RuntimeSlotSnapshot>,
    events: VecDeque<NodeRuntimeEvent>,
}

impl NodeRuntimeState {
    fn new(
        node_id: String,
        cloudflared_enabled: bool,
        ddns_enabled: bool,
        ingress_runtime: IngressRuntime,
    ) -> Self {
        let now = Utc::now();
        let now_str = rfc3339(now);
        let mut components = BTreeMap::new();
        components.insert(
            RuntimeComponent::Xp,
            ComponentRuntimeStatus {
                component: RuntimeComponent::Xp,
                status: RuntimeStatus::Up,
                last_ok_at: Some(now_str.clone()),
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
            },
        );
        components.insert(
            RuntimeComponent::Xray,
            ComponentRuntimeStatus {
                component: RuntimeComponent::Xray,
                status: if ingress_runtime == IngressRuntime::Xray {
                    RuntimeStatus::Unknown
                } else {
                    RuntimeStatus::Disabled
                },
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
            },
        );
        components.insert(
            RuntimeComponent::Cloudflared,
            ComponentRuntimeStatus {
                component: RuntimeComponent::Cloudflared,
                status: if cloudflared_enabled {
                    RuntimeStatus::Unknown
                } else {
                    RuntimeStatus::Disabled
                },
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
            },
        );
        components.insert(
            RuntimeComponent::Ddns,
            ComponentRuntimeStatus {
                component: RuntimeComponent::Ddns,
                status: if ddns_enabled {
                    RuntimeStatus::Unknown
                } else {
                    RuntimeStatus::Disabled
                },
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
            },
        );

        let ingress_status = IngressRuntimeSnapshot::new(ingress_runtime);
        let mut summary_statuses = components
            .values()
            .map(|item| item.status)
            .collect::<Vec<_>>();
        if ingress_runtime == IngressRuntime::XpProxy {
            summary_statuses.push(ingress_status.status);
        }
        let summary_status = compute_summary(summary_statuses);

        Self {
            node_id,
            summary: NodeRuntimeSummary {
                status: summary_status,
                updated_at: now_str,
            },
            components,
            ingress_runtime,
            ingress_status,
            slot_statuses: BTreeMap::new(),
            events: VecDeque::new(),
        }
    }

    fn load_from(
        persisted: PersistedRuntime,
        cloudflared_enabled: bool,
        ddns_enabled: bool,
        ingress_runtime: IngressRuntime,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        if persisted.schema_version != RUNTIME_SCHEMA_VERSION {
            return None;
        }

        let mut state = Self::new(
            persisted.node_id,
            cloudflared_enabled,
            ddns_enabled,
            ingress_runtime,
        );
        for component in persisted.components {
            state.components.insert(component.component, component);
        }
        if let Some(ingress) = persisted.ingress_runtime
            && ingress.runtime == ingress_runtime.as_str()
        {
            state.ingress_status = ingress;
        }
        state.normalize_ingress_status();
        for slot in persisted.slots {
            state.slot_statuses.insert(
                slot.slot_start,
                RuntimeSlotSnapshot {
                    status: slot.status,
                    components: slot.components,
                },
            );
        }
        for event in persisted.events {
            state.events.push_back(event);
        }
        state.prune(now);
        state.recompute_summary(now);
        Some(state)
    }

    fn to_persisted(&self) -> PersistedRuntime {
        PersistedRuntime {
            schema_version: RUNTIME_SCHEMA_VERSION,
            node_id: self.node_id.clone(),
            components: self.components.values().cloned().collect(),
            ingress_runtime: Some(self.ingress_status.clone()),
            slots: self
                .slot_statuses
                .iter()
                .map(|(slot_start, snapshot)| NodeRuntimeHistorySlot {
                    slot_start: slot_start.clone(),
                    status: snapshot.status,
                    components: snapshot.components.clone(),
                })
                .collect(),
            events: self.events.iter().cloned().collect(),
        }
    }

    fn recompute_summary(&mut self, now: DateTime<Utc>) -> bool {
        let mut statuses = self
            .components
            .values()
            .map(|item| item.status)
            .collect::<Vec<_>>();
        if self.ingress_runtime == IngressRuntime::XpProxy {
            statuses.push(self.ingress_status.status);
        }
        let next = compute_summary(statuses);
        if self.summary.status != next {
            self.summary.status = next;
            self.summary.updated_at = rfc3339(now);
            return true;
        }
        false
    }

    fn normalize_ingress_status(&mut self) {
        match self.ingress_runtime {
            IngressRuntime::Xray => {
                if let Some(xray) = self.components.get_mut(&RuntimeComponent::Xray)
                    && xray.status == RuntimeStatus::Disabled
                {
                    disable_component_status(xray);
                    xray.status = RuntimeStatus::Unknown;
                }
                if let Some(xray) = self.components.get(&RuntimeComponent::Xray) {
                    self.ingress_status =
                        IngressRuntimeSnapshot::from_component(self.ingress_runtime, xray);
                }
            }
            IngressRuntime::XpProxy => {
                if let Some(xray) = self.components.get_mut(&RuntimeComponent::Xray) {
                    disable_component_status(xray);
                }
                if self.ingress_status.runtime != self.ingress_runtime.as_str() {
                    self.ingress_status = IngressRuntimeSnapshot::new(self.ingress_runtime);
                }
            }
        }
    }

    fn record_slot(&mut self, now: DateTime<Utc>) -> bool {
        let slot_start = slot_key(now);
        let snapshot = RuntimeSlotSnapshot {
            status: self.summary.status,
            components: current_slot_components(
                &self.components,
                self.ingress_runtime,
                self.ingress_status.status,
            ),
        };
        match self.slot_statuses.get(&slot_start) {
            Some(current) if current == &snapshot => false,
            _ => {
                self.slot_statuses.insert(slot_start, snapshot);
                true
            }
        }
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        let slot_cutoff = slot_key(now - ChronoDuration::days(EVENT_WINDOW_DAYS));
        while let Some((key, _)) = self.slot_statuses.first_key_value() {
            if key >= &slot_cutoff {
                break;
            }
            let stale = key.clone();
            self.slot_statuses.remove(&stale);
        }
        while self.slot_statuses.len() > SLOT_WINDOW {
            let Some((key, _)) = self.slot_statuses.first_key_value() else {
                break;
            };
            let stale = key.clone();
            self.slot_statuses.remove(&stale);
        }

        let event_cutoff = rfc3339(now - ChronoDuration::days(EVENT_WINDOW_DAYS));
        while let Some(last) = self.events.back() {
            if last.occurred_at >= event_cutoff {
                break;
            }
            self.events.pop_back();
        }
        while self.events.len() > MAX_EVENTS {
            self.events.pop_back();
        }
    }

    fn recent_slots(&self, now: DateTime<Utc>) -> Vec<NodeRuntimeHistorySlot> {
        let mut slots = Vec::with_capacity(SLOT_WINDOW);
        let current = truncate_to_half_hour(now);
        for i in (0..SLOT_WINDOW).rev() {
            let at = current - ChronoDuration::minutes((i as i64) * 30);
            let key = rfc3339(at);
            slots.push(NodeRuntimeHistorySlot {
                slot_start: key.clone(),
                status: self
                    .slot_statuses
                    .get(&key)
                    .map(|snapshot| snapshot.status)
                    .unwrap_or(RuntimeSummaryStatus::Unknown),
                components: self
                    .slot_statuses
                    .get(&key)
                    .map(|snapshot| snapshot.components.clone())
                    .unwrap_or_default(),
            });
        }
        slots
    }
}

#[derive(Clone)]
pub struct NodeRuntimeHandle {
    inner: Arc<RwLock<NodeRuntimeState>>,
    events_tx: broadcast::Sender<NodeRuntimeEvent>,
    persistence_path: Arc<PathBuf>,
}

impl NodeRuntimeHandle {
    pub fn from_config(config: &Config, node_id: String) -> Self {
        let cloudflared_enabled = config.cloudflared_monitoring_enabled();
        let ddns_enabled = config.cloudflare_ddns_enabled;
        let ingress_runtime = crate::ingress_runtime::selected().unwrap_or_else(|error| {
            warn!(%error, "read ingress runtime state; assuming legacy xray for runtime status");
            IngressRuntime::Xray
        });
        Self::new(
            config.data_dir.join("service_runtime.json"),
            node_id,
            cloudflared_enabled,
            ddns_enabled,
            ingress_runtime,
        )
    }

    fn new(
        persistence_path: PathBuf,
        node_id: String,
        cloudflared_enabled: bool,
        ddns_enabled: bool,
        ingress_runtime: IngressRuntime,
    ) -> Self {
        let now = Utc::now();
        let (events_tx, _) = broadcast::channel::<NodeRuntimeEvent>(512);

        let state = load_persisted_state(
            &persistence_path,
            cloudflared_enabled,
            ddns_enabled,
            ingress_runtime,
            now,
        )
        .unwrap_or_else(|| {
            NodeRuntimeState::new(node_id, cloudflared_enabled, ddns_enabled, ingress_runtime)
        });

        let mut state = state;
        if let Some(ddns) = state.components.get_mut(&RuntimeComponent::Ddns) {
            ddns.status = if !ddns_enabled {
                RuntimeStatus::Disabled
            } else if ddns.status == RuntimeStatus::Disabled {
                RuntimeStatus::Unknown
            } else {
                ddns.status
            };
        }
        state.normalize_ingress_status();

        Self {
            inner: Arc::new(RwLock::new(state)),
            events_tx,
            persistence_path: Arc::new(persistence_path),
        }
    }

    pub async fn snapshot(&self, event_limit: usize) -> LocalNodeRuntimeSnapshot {
        let now = Utc::now();
        let state = self.inner.read().await;
        LocalNodeRuntimeSnapshot {
            node_id: state.node_id.clone(),
            summary: state.summary.clone(),
            components: state.components.values().cloned().collect(),
            ingress_runtime: Some(state.ingress_status.clone()),
            recent_slots: state.recent_slots(now),
            events: state.events.iter().take(event_limit).cloned().collect(),
        }
    }

    pub async fn ingress_runtime(&self) -> IngressRuntime {
        self.inner.read().await.ingress_runtime
    }

    pub async fn ingress_snapshot(&self) -> Option<IngressRuntimeSnapshot> {
        Some(self.inner.read().await.ingress_status.clone())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NodeRuntimeEvent> {
        self.events_tx.subscribe()
    }

    pub async fn apply_probe_snapshots(
        &self,
        now: DateTime<Utc>,
        xray: XrayHealthSnapshot,
        cloudflared: CloudflaredHealthSnapshot,
        ddns: DdnsStatusSnapshot,
        native_proxy: Option<NativeProxyHealthSnapshot>,
    ) {
        let xray_component = map_xray_component(xray);
        let cloudflared_component = map_cloudflared_component(cloudflared);
        let ddns_component = map_ddns_component(ddns);

        let mut events_to_emit: Vec<NodeRuntimeEvent> = Vec::new();
        let mut should_persist = false;

        {
            let mut state = self.inner.write().await;

            if state.ingress_runtime == IngressRuntime::Xray {
                should_persist |=
                    apply_component_update(&mut state, xray_component, now, &mut events_to_emit);
                if let Some(xray) = state.components.get(&RuntimeComponent::Xray) {
                    state.ingress_status =
                        IngressRuntimeSnapshot::from_component(state.ingress_runtime, xray);
                }
            } else {
                if let Some(xray) = state.components.get_mut(&RuntimeComponent::Xray)
                    && disable_component_status(xray)
                {
                    should_persist = true;
                }
                if let Some(native) = native_proxy {
                    let next = IngressRuntimeSnapshot {
                        runtime: state.ingress_runtime.as_str().to_string(),
                        status: native.status,
                        last_ok_at: native.last_ok_at.map(rfc3339),
                        last_fail_at: native.last_fail_at.map(rfc3339),
                        down_since: native.down_since.map(rfc3339),
                        consecutive_failures: native.consecutive_failures,
                        generation: native.generation,
                        generation_state: native.generation_state,
                        last_error: native.last_error,
                    };
                    if state.ingress_status != next {
                        should_persist |= persisted_ingress_changed(&state.ingress_status, &next);
                        state.ingress_status = next;
                    }
                }
            }
            should_persist |=
                apply_component_update(&mut state, cloudflared_component, now, &mut events_to_emit);
            should_persist |=
                apply_component_update(&mut state, ddns_component, now, &mut events_to_emit);

            if state.recompute_summary(now) {
                should_persist = true;
            }
            if state.record_slot(now) {
                should_persist = true;
            }

            for event in &events_to_emit {
                state.events.push_front(event.clone());
            }
            state.prune(now);
        }

        for event in events_to_emit {
            let _ = self.events_tx.send(event);
        }

        if should_persist {
            self.persist().await;
        }
    }

    async fn persist(&self) {
        let persisted = {
            let state = self.inner.read().await;
            state.to_persisted()
        };
        if let Err(err) = persist_runtime(&self.persistence_path, &persisted) {
            warn!(error = %err, path = %self.persistence_path.display(), "persist service runtime");
        }
    }

    #[cfg(test)]
    fn test_new(
        path: PathBuf,
        node_id: String,
        cloudflared_enabled: bool,
        ddns_enabled: bool,
        ingress_runtime: IngressRuntime,
    ) -> Self {
        Self::new(
            path,
            node_id,
            cloudflared_enabled,
            ddns_enabled,
            ingress_runtime,
        )
    }
}

pub fn spawn_node_runtime_monitor(
    config: Arc<Config>,
    node_id: String,
    xray_health: XrayHealthHandle,
    cloudflared_health: CloudflaredHealthHandle,
    ddns_health: DdnsHealthHandle,
) -> (NodeRuntimeHandle, tokio::task::JoinHandle<()>) {
    let runtime = NodeRuntimeHandle::from_config(&config, node_id);
    let runtime_clone = runtime.clone();

    let task = tokio::spawn(async move {
        let native_socket = crate::ingress_runtime::control_socket_path();
        let mut native_proxy_probe = NativeProxyProbe::default();
        let native_fails_before_down = config.xray_health_fails_before_down as u32;
        let interval_secs = std::cmp::max(
            1,
            std::cmp::min(
                config.xray_health_interval_secs,
                config.cloudflared_health_interval_secs,
            ),
        );
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            ticker.tick().await;
            let now = Utc::now();
            let xray = xray_health.snapshot().await;
            let cloudflared = cloudflared_health.snapshot().await;
            let ddns = ddns_health.snapshot().await;
            let native_proxy = if runtime_clone.ingress_runtime().await == IngressRuntime::XpProxy {
                Some(
                    native_proxy_probe
                        .observe(&native_socket, native_fails_before_down, now)
                        .await,
                )
            } else {
                None
            };
            runtime_clone
                .apply_probe_snapshots(now, xray, cloudflared, ddns, native_proxy)
                .await;
        }
    });

    (runtime, task)
}

fn apply_component_update(
    state: &mut NodeRuntimeState,
    next: ComponentRuntimeStatus,
    now: DateTime<Utc>,
    events: &mut Vec<NodeRuntimeEvent>,
) -> bool {
    let previous = state.components.get(&next.component).cloned();
    state.components.insert(next.component, next.clone());
    let Some(previous) = previous else {
        return true;
    };

    let should_persist = persisted_component_changed(&previous, &next);
    if previous.status != next.status {
        events.push(NodeRuntimeEvent {
            event_id: new_ulid_string(),
            occurred_at: rfc3339(now),
            component: next.component,
            kind: NodeRuntimeEventKind::StatusChanged,
            message: format!(
                "{} status changed: {} -> {}",
                next.component.as_str(),
                previous.status.as_str(),
                next.status.as_str()
            ),
            from_status: Some(previous.status),
            to_status: Some(next.status),
        });
    }

    if next.restart_attempts > previous.restart_attempts {
        let restart_time = next.last_restart_at.clone().unwrap_or_else(|| rfc3339(now));
        let restart_fail = next.last_restart_fail_at.as_ref() == Some(&restart_time);

        events.push(NodeRuntimeEvent {
            event_id: new_ulid_string(),
            occurred_at: restart_time.clone(),
            component: next.component,
            kind: NodeRuntimeEventKind::RestartRequested,
            message: format!("{} restart requested", next.component.as_str()),
            from_status: None,
            to_status: Some(next.status),
        });
        events.push(NodeRuntimeEvent {
            event_id: new_ulid_string(),
            occurred_at: restart_time,
            component: next.component,
            kind: if restart_fail {
                NodeRuntimeEventKind::RestartFailed
            } else {
                NodeRuntimeEventKind::RestartSucceeded
            },
            message: if restart_fail {
                format!("{} restart request failed", next.component.as_str())
            } else {
                format!("{} restart request accepted", next.component.as_str())
            },
            from_status: None,
            to_status: Some(next.status),
        });
    }

    should_persist
}

/// Probe timestamps move on every health check. Persisting them rewrites the full runtime file
/// without changing any durable state, so only meaningful component changes reach disk.
fn persisted_component_changed(
    previous: &ComponentRuntimeStatus,
    next: &ComponentRuntimeStatus,
) -> bool {
    previous.component != next.component
        || previous.status != next.status
        || previous.last_fail_at != next.last_fail_at
        || previous.down_since != next.down_since
        || previous.consecutive_failures != next.consecutive_failures
        || previous.recoveries_observed != next.recoveries_observed
        || previous.restart_attempts != next.restart_attempts
        || previous.last_restart_at != next.last_restart_at
        || previous.last_restart_fail_at != next.last_restart_fail_at
        || previous.last_error != next.last_error
        || previous.current_ipv4 != next.current_ipv4
        || previous.current_ipv6 != next.current_ipv6
        || previous.fast_mode_until != next.fast_mode_until
}

fn map_xray_component(snapshot: XrayHealthSnapshot) -> ComponentRuntimeStatus {
    ComponentRuntimeStatus {
        component: RuntimeComponent::Xray,
        status: match snapshot.status {
            XrayStatus::Unknown => RuntimeStatus::Unknown,
            XrayStatus::Up => RuntimeStatus::Up,
            XrayStatus::Down => RuntimeStatus::Down,
        },
        last_ok_at: snapshot.last_ok_at.map(rfc3339),
        last_fail_at: snapshot.last_fail_at.map(rfc3339),
        down_since: snapshot.down_since.map(rfc3339),
        consecutive_failures: snapshot.consecutive_failures,
        recoveries_observed: snapshot.recoveries_observed,
        restart_attempts: snapshot.restart_attempts,
        last_restart_at: snapshot.last_restart_at.map(rfc3339),
        last_restart_fail_at: snapshot.last_restart_fail_at.map(rfc3339),
        last_sync_at: None,
        current_ipv4: None,
        current_ipv6: None,
        fast_mode_until: None,
        last_error: None,
    }
}

fn map_cloudflared_component(snapshot: CloudflaredHealthSnapshot) -> ComponentRuntimeStatus {
    ComponentRuntimeStatus {
        component: RuntimeComponent::Cloudflared,
        status: match snapshot.status {
            CloudflaredStatus::Disabled => RuntimeStatus::Disabled,
            CloudflaredStatus::Unknown => RuntimeStatus::Unknown,
            CloudflaredStatus::Up => RuntimeStatus::Up,
            CloudflaredStatus::Down => RuntimeStatus::Down,
        },
        last_ok_at: snapshot.last_ok_at.map(rfc3339),
        last_fail_at: snapshot.last_fail_at.map(rfc3339),
        down_since: snapshot.down_since.map(rfc3339),
        consecutive_failures: snapshot.consecutive_failures,
        recoveries_observed: snapshot.recoveries_observed,
        restart_attempts: snapshot.restart_attempts,
        last_restart_at: snapshot.last_restart_at.map(rfc3339),
        last_restart_fail_at: snapshot.last_restart_fail_at.map(rfc3339),
        last_sync_at: None,
        current_ipv4: None,
        current_ipv6: None,
        fast_mode_until: None,
        last_error: None,
    }
}

fn map_ddns_component(snapshot: DdnsStatusSnapshot) -> ComponentRuntimeStatus {
    ComponentRuntimeStatus {
        component: RuntimeComponent::Ddns,
        status: match snapshot.status {
            DdnsStatus::Disabled => RuntimeStatus::Disabled,
            DdnsStatus::Unknown => RuntimeStatus::Unknown,
            DdnsStatus::Up => RuntimeStatus::Up,
            DdnsStatus::Degraded => RuntimeStatus::Degraded,
            DdnsStatus::Down => RuntimeStatus::Down,
        },
        last_ok_at: snapshot.last_ok_at.map(rfc3339),
        last_fail_at: snapshot.last_fail_at.map(rfc3339),
        down_since: snapshot.down_since.map(rfc3339),
        consecutive_failures: snapshot.consecutive_failures,
        recoveries_observed: snapshot.recoveries_observed,
        restart_attempts: 0,
        last_restart_at: None,
        last_restart_fail_at: None,
        last_sync_at: snapshot.last_sync_at.map(rfc3339),
        current_ipv4: snapshot.current_ipv4,
        current_ipv6: snapshot.current_ipv6,
        fast_mode_until: snapshot.fast_mode_until.map(rfc3339),
        last_error: snapshot.last_error,
    }
}

fn compute_summary<I>(statuses: I) -> RuntimeSummaryStatus
where
    I: IntoIterator<Item = RuntimeStatus>,
{
    let statuses: Vec<_> = statuses
        .into_iter()
        .filter(|status| *status != RuntimeStatus::Disabled)
        .collect();
    if statuses.is_empty() {
        return RuntimeSummaryStatus::Unknown;
    }

    let all_up = statuses.iter().all(|status| *status == RuntimeStatus::Up);
    if all_up {
        return RuntimeSummaryStatus::Up;
    }

    let all_down = statuses.iter().all(|status| *status == RuntimeStatus::Down);
    if all_down {
        return RuntimeSummaryStatus::Down;
    }

    if statuses.contains(&RuntimeStatus::Down) {
        return RuntimeSummaryStatus::Degraded;
    }

    if statuses.contains(&RuntimeStatus::Degraded) {
        return RuntimeSummaryStatus::Degraded;
    }

    if statuses.contains(&RuntimeStatus::Unknown) {
        return RuntimeSummaryStatus::Unknown;
    }

    RuntimeSummaryStatus::Degraded
}

fn truncate_to_half_hour(at: DateTime<Utc>) -> DateTime<Utc> {
    let minute = if at.minute() < 30 { 0 } else { 30 };
    at.with_minute(minute)
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .unwrap_or(at)
}

fn slot_key(at: DateTime<Utc>) -> String {
    rfc3339(truncate_to_half_hour(at))
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn load_persisted_state(
    path: &PathBuf,
    cloudflared_enabled: bool,
    ddns_enabled: bool,
    ingress_runtime: IngressRuntime,
    now: DateTime<Utc>,
) -> Option<NodeRuntimeState> {
    let raw = fs::read(path).ok()?;
    let parsed = serde_json::from_slice::<PersistedRuntime>(&raw).ok()?;
    NodeRuntimeState::load_from(
        parsed,
        cloudflared_enabled,
        ddns_enabled,
        ingress_runtime,
        now,
    )
}

fn persist_runtime(path: &PathBuf, payload: &PersistedRuntime) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create parent dir: {e}"))?;
    }

    let bytes = serde_json::to_vec_pretty(payload).map_err(|e| format!("serialize: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("write tmp: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename tmp: {e}"))?;
    Ok(())
}

#[cfg(test)]
#[path = "node_runtime_tests.rs"]
mod tests;
