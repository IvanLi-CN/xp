//! Cross-platform in-process client runtime for desktop and mobile shells (ADR 0056).

use crate::config::{ClientConfig, TunConfig, build_routing_snapshot_with_protector};
use crate::dispatch::Dispatcher;
use crate::dns::Resolver;
use crate::fetch::FetchOptions;
use crate::local_inbounds;
use crate::local_proxy::{
    self, LocalProxyContext, LocalProxyHandle, VlanDialerSlot, VlanPriorityCidrs,
};
use crate::metrics::{Metrics, MetricsSnapshot};
use crate::netstack::{Netstack, NetstackConfig};
use crate::packet_io::PacketIo;
use crate::profile::ResourceProfile;
use anyhow::{Context, Result};
use smoltcp::wire::IpAddress;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;
use xp_transport::SocketProtector;

/// Generation state mirrored from the OpenWrt control surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    Idle,
    Prepared,
    Active,
    Stopped,
    Rejected,
}

/// Startup options for an embedded [`ClientRuntime`].
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    pub profile: ResourceProfile,
    pub protector: Option<Arc<dyn SocketProtector>>,
    pub local_proxy_listen: Option<SocketAddr>,
    pub vlan_priority_cidrs: Option<VlanPriorityCidrs>,
    pub vlan_tcp_dialer: Option<VlanDialerSlot>,
}

/// Read-only status snapshot exposed to Slint UI layers (never contains credentials).
#[derive(Debug, Clone)]
pub struct RuntimeStatus {
    pub version: &'static str,
    pub profile: ResourceProfile,
    pub state: RuntimeState,
    pub generation: u64,
    pub local_proxy_addr: Option<SocketAddr>,
    pub tun_attached: bool,
    pub metrics: MetricsSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalInboundRuntimeStatus {
    Listening { addr: SocketAddr },
    Error(String),
}

struct InboundSlot {
    listen: SocketAddr,
    target: crate::routing::PolicyTarget,
    state: InboundState,
}

enum InboundState {
    Running(LocalProxyHandle),
    Failed(String),
}

struct PendingSnapshot {
    generation: u64,
    snapshot: crate::dispatch::RoutingSnapshot,
}

/// Embeddable single-process client engine shared by desktop and mobile apps.
pub struct ClientRuntime {
    profile: ResourceProfile,
    generation: AtomicU64,
    next_prepared: AtomicU64,
    state: Mutex<RuntimeState>,
    pending: Mutex<Option<PendingSnapshot>>,
    protector: Mutex<Option<Arc<dyn SocketProtector>>>,
    bootstrap_dns: SocketAddr,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
    health_task: Mutex<Option<JoinHandle<()>>>,
    local_proxy: Mutex<Option<LocalProxyHandle>>,
    local_proxy_addr: Mutex<Option<SocketAddr>>,
    local_inbounds: Mutex<BTreeMap<String, InboundSlot>>,
    local_inbound_reconcile: tokio::sync::Mutex<()>,
    vlan_priority_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
    tun_task: Mutex<Option<JoinHandle<std::io::Result<()>>>>,
}

impl ClientRuntime {
    pub async fn start(config: &ClientConfig, options: RuntimeOptions) -> Result<Self> {
        config.validate_with(options.profile)?;
        let snapshot = build_routing_snapshot_with_protector(
            config,
            options.profile,
            None,
            options.protector.clone(),
        )
        .await?;
        let bootstrap_dns = snapshot.dns_upstream;
        let tunnel_dns: SocketAddr =
            config.dns.upstream.parse().with_context(|| {
                format!("dns.upstream {} is not host:port", config.dns.upstream)
            })?;
        let active_protector = snapshot.protector.clone();
        let metrics = Arc::new(Metrics::new());
        let dispatcher = Arc::new(Dispatcher::new(snapshot));
        let resolver = Arc::new(Resolver::with_profile(
            tunnel_dns,
            config.dns.cache_entries,
            options.profile,
        ));
        let vlan_priority_cidrs = options
            .vlan_priority_cidrs
            .unwrap_or_else(local_proxy::empty_vlan_priority_cidrs);
        let vlan_dialer = options
            .vlan_tcp_dialer
            .unwrap_or_else(local_proxy::empty_vlan_dialer_slot);
        let (local_proxy, local_proxy_addr) = match options.local_proxy_listen {
            Some(listen) => {
                let allow_lan = local_inbounds::mixed_listen_allow_lan(config);
                let handle = local_proxy::spawn_system_proxy_with_vlan_dialer(
                    listen,
                    allow_lan,
                    Arc::clone(&dispatcher),
                    Arc::clone(&resolver),
                    Arc::clone(&metrics),
                    Arc::clone(&vlan_priority_cidrs),
                    Arc::clone(&vlan_dialer),
                )
                .await?;
                let addr = handle.local_addr();
                (Some(handle), Some(addr))
            }
            None => (None, None),
        };
        let local_inbound_context = LocalProxyContext {
            dispatcher: Arc::clone(&dispatcher),
            resolver: Arc::clone(&resolver),
            metrics: Arc::clone(&metrics),
            vlan_cidrs: Arc::clone(&vlan_priority_cidrs),
            vlan_dialer: Arc::clone(&vlan_dialer),
        };
        let local_inbounds = spawn_local_inbounds(config, &local_inbound_context).await;
        let health_task = tokio::spawn(crate::health::run(
            Arc::clone(&dispatcher),
            Arc::clone(&resolver),
        ));
        Ok(Self {
            profile: options.profile,
            generation: AtomicU64::new(1),
            next_prepared: AtomicU64::new(2),
            state: Mutex::new(RuntimeState::Active),
            pending: Mutex::new(None),
            protector: Mutex::new(active_protector),
            bootstrap_dns,
            dispatcher,
            resolver,
            metrics,
            health_task: Mutex::new(Some(health_task)),
            local_proxy: Mutex::new(local_proxy),
            local_proxy_addr: Mutex::new(local_proxy_addr),
            local_inbounds: Mutex::new(local_inbounds),
            local_inbound_reconcile: tokio::sync::Mutex::new(()),
            vlan_priority_cidrs,
            vlan_dialer,
            tun_task: Mutex::new(None),
        })
    }

    pub fn local_proxy_addr(&self) -> Option<SocketAddr> {
        *self.local_proxy_addr.lock().expect("local proxy addr")
    }

    pub fn local_inbound_statuses(&self) -> BTreeMap<String, LocalInboundRuntimeStatus> {
        self.local_inbounds
            .lock()
            .expect("local inbounds")
            .iter()
            .map(|(key, slot)| {
                let status = match &slot.state {
                    InboundState::Running(handle) => LocalInboundRuntimeStatus::Listening {
                        addr: handle.local_addr(),
                    },
                    InboundState::Failed(error) => LocalInboundRuntimeStatus::Error(error.clone()),
                };
                (key.clone(), status)
            })
            .collect()
    }

    /// Attaches a pre-bound loopback mixed proxy listener to this running runtime.
    pub fn attach_local_proxy(&self, listener: std::net::TcpListener) -> Result<SocketAddr> {
        let _guard = tokio::runtime::Handle::try_current()
            .context("attach_local_proxy requires active Tokio runtime")?;
        let local_addr = listener.local_addr().context("local proxy local_addr")?;
        let allow_lan = if local_addr.ip().is_unspecified() {
            true
        } else if local_addr.ip().is_loopback() {
            false
        } else {
            anyhow::bail!("local proxy listen {local_addr} must be loopback or unspecified");
        };
        if let Some(prev) = self.local_proxy.lock().expect("local proxy").take() {
            tokio::spawn(prev.shutdown());
        }
        let handle = local_proxy::spawn_with_listener_and_vlan_dialer_and_lan(
            listener,
            allow_lan,
            Arc::clone(&self.dispatcher),
            Arc::clone(&self.resolver),
            Arc::clone(&self.metrics),
            Arc::clone(&self.vlan_priority_cidrs),
            Arc::clone(&self.vlan_dialer),
        )?;
        let addr = handle.local_addr();
        *self.local_proxy.lock().expect("local proxy") = Some(handle);
        *self.local_proxy_addr.lock().expect("local proxy addr") = Some(addr);
        Ok(addr)
    }

    pub fn dispatcher(&self) -> Arc<Dispatcher> {
        Arc::clone(&self.dispatcher)
    }

    pub fn resolver(&self) -> Arc<Resolver> {
        Arc::clone(&self.resolver)
    }

    pub fn metrics(&self) -> Arc<Metrics> {
        Arc::clone(&self.metrics)
    }

    /// Stages a validated configuration snapshot and returns its monotonic generation.
    pub async fn prepare(&self, config: &ClientConfig) -> Result<u64> {
        let protector = self.protector.lock().expect("protector").clone();
        self.prepare_inner(config, false, true, protector).await
    }

    async fn prepare_inner(
        &self,
        config: &ClientConfig,
        reset_health: bool,
        mark_rejected_on_err: bool,
        protector: Option<Arc<dyn SocketProtector>>,
    ) -> Result<u64> {
        if let Err(error) = config.validate_with(self.profile) {
            if mark_rejected_on_err {
                *self.state.lock().expect("state") = RuntimeState::Rejected;
            }
            return Err(error);
        }
        let health = if reset_health {
            None
        } else {
            let previous = self.dispatcher.snapshot();
            let next_fingerprints = config.endpoint_fingerprints();
            let changed: std::collections::BTreeSet<String> = previous
                .endpoint_fingerprints
                .keys()
                .chain(next_fingerprints.keys())
                .filter(|id| previous.endpoint_fingerprints.get(*id) != next_fingerprints.get(*id))
                .cloned()
                .collect();
            Some(Arc::new(previous.rules.groups.health().filtered(&changed)))
        };
        let snapshot =
            match build_routing_snapshot_with_protector(config, self.profile, health, protector)
                .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    if mark_rejected_on_err {
                        *self.state.lock().expect("state") = RuntimeState::Rejected;
                    }
                    return Err(error);
                }
            };
        let generation = self.next_prepared.fetch_add(1, Ordering::SeqCst);
        *self.pending.lock().expect("pending") = Some(PendingSnapshot {
            generation,
            snapshot,
        });
        *self.state.lock().expect("state") = RuntimeState::Prepared;
        Ok(generation)
    }

    /// Activates the exact staged generation; stale generations fail closed.
    pub fn activate(&self, generation: u64) -> Result<u64> {
        let mut pending_guard = self.pending.lock().expect("pending");
        let Some(staged) = pending_guard.as_ref() else {
            anyhow::bail!("no snapshot is prepared for activation");
        };
        if staged.generation != generation {
            let current = staged.generation;
            anyhow::bail!("generation {generation} is stale: snapshot {current} is pending");
        }
        let staged = pending_guard.take().expect("checked pending");
        let mode = staged.snapshot.mode;
        let pools = staged.snapshot.pools.len();
        let dns_route = staged
            .snapshot
            .format_dns_route(&staged.snapshot.dns_route());
        let cleared = self.dispatcher.replace(staged.snapshot);
        if cleared {
            self.resolver.clear_cache();
        }
        crate::client_log::info(format!(
            "runtime activated generation={generation} mode={mode:?} pools={pools} \
             dns_route={dns_route} dns_cache_cleared={cleared}"
        ));
        self.generation.store(generation, Ordering::SeqCst);
        *self.state.lock().expect("state") = RuntimeState::Active;
        Ok(generation)
    }

    /// Convenience helper combining [`prepare`](Self::prepare) and [`activate`](Self::activate).
    pub async fn reload(&self, config: &ClientConfig) -> Result<u64> {
        let generation = self.prepare(config).await?;
        let generation = self.activate(generation)?;
        self.reconcile_local_inbounds(config).await;
        Ok(generation)
    }

    async fn reconcile_local_inbounds(&self, config: &ClientConfig) {
        let _guard = self.local_inbound_reconcile.lock().await;
        let desired = desired_local_inbounds(config);
        let mut removed = Vec::new();
        {
            let mut slots = self.local_inbounds.lock().expect("local inbounds");
            let keys: Vec<String> = slots.keys().cloned().collect();
            for key in keys {
                let keep = slots.get(&key).is_some_and(|slot| {
                    desired.get(&key).is_some_and(|want| {
                        slot.listen == want.listen
                            && slot.target == want.target
                            && matches!(slot.state, InboundState::Running(_))
                    })
                });
                if !keep && let Some(slot) = slots.remove(&key) {
                    removed.push(slot);
                }
            }
        }
        for slot in removed {
            if let InboundState::Running(handle) = slot.state {
                handle.shutdown().await;
            }
        }
        let mut started = Vec::new();
        let context = LocalProxyContext {
            dispatcher: Arc::clone(&self.dispatcher),
            resolver: Arc::clone(&self.resolver),
            metrics: Arc::clone(&self.metrics),
            vlan_cidrs: Arc::clone(&self.vlan_priority_cidrs),
            vlan_dialer: Arc::clone(&self.vlan_dialer),
        };
        for (key, want) in desired {
            if self
                .local_inbounds
                .lock()
                .expect("local inbounds")
                .contains_key(&key)
            {
                continue;
            }
            let state = spawn_local_inbound(
                want.listen,
                want.allow_lan,
                want.target.clone(),
                context.clone(),
            )
            .await;
            started.push((
                key,
                InboundSlot {
                    listen: want.listen,
                    target: want.target,
                    state,
                },
            ));
        }
        let mut slots = self.local_inbounds.lock().expect("local inbounds");
        for (key, slot) in started {
            slots.insert(key, slot);
        }
    }

    /// Immediately evicts cached DNS answers and active transport pools without reloading.
    pub async fn reset_pools(&self) {
        self.resolver.clear_cache();
        self.dispatcher.reset_pools().await;
    }

    /// Rebuilds pools and clears stale DNS/health state after a network change or wakeup.
    pub async fn notify_network_changed(
        &self,
        config: &ClientConfig,
        protector: Option<Arc<dyn SocketProtector>>,
    ) -> Result<u64> {
        config.validate_with(self.profile)?;
        crate::client_log::info(
            "runtime network changed: resetting pools, dns cache, and health state",
        );
        self.resolver.clear_cache();
        self.dispatcher.reset_pools().await;
        let generation = self
            .prepare_inner(config, true, false, protector.clone())
            .await?;
        let active_gen = self.activate(generation)?;
        *self.protector.lock().expect("protector") = protector;
        Ok(active_gen)
    }

    /// Attaches a platform packet I/O handle (Android `tunFd`, macOS `utun`, or memory pair).
    pub fn attach_packet_io<P>(&self, io: P, tun: &TunConfig, config: &ClientConfig) -> Result<()>
    where
        P: PacketIo + Send + 'static,
    {
        self.detach_packet_io();
        let stack_config = NetstackConfig {
            address: IpAddress::v4(10, 0, 0, 1),
            prefix_len: 30,
            mtu: tun.mtu,
            max_connections: config.limits.max_connections,
            buffer_bytes: config.limits.tcp_buffer_kib.saturating_mul(1024),
            dns_inflight: self.profile.dns_inflight(),
        };
        let stack =
            Netstack::new(stack_config, Arc::clone(&self.metrics)).context("create netstack")?;
        let dispatcher = Arc::clone(&self.dispatcher);
        let resolver = Arc::clone(&self.resolver);
        let handle = tokio::spawn(stack.run(io, dispatcher, resolver));
        *self.tun_task.lock().expect("tun task") = Some(handle);
        Ok(())
    }

    pub fn detach_packet_io(&self) {
        if let Some(handle) = self.tun_task.lock().expect("tun task").take() {
            handle.abort();
        }
    }

    /// Returns protected `no_proxy` fetch options matching this runtime's active protector.
    pub fn fetch_options(&self) -> FetchOptions {
        FetchOptions {
            protector: self.protector.lock().expect("protector").clone(),
            dns_upstream: Some(self.bootstrap_dns),
            skip_builtin_external_fetch: false,
        }
    }

    /// Returns advisory device-reporting headers backed by an atomic `device-id` file.
    pub fn pull_headers(&self, config_path: &Path) -> Result<Vec<(String, String)>> {
        let device_id = crate::store::ensure_device_id(config_path)?;
        Ok(vec![
            ("x-xp-client-device".to_owned(), device_id),
            (
                "x-xp-client-version".to_owned(),
                crate::version().to_owned(),
            ),
        ])
    }

    pub fn status(&self) -> RuntimeStatus {
        let tun_attached = self
            .tun_task
            .lock()
            .expect("tun task")
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        RuntimeStatus {
            version: crate::version(),
            profile: self.profile,
            state: *self.state.lock().expect("state"),
            generation: self.generation.load(Ordering::SeqCst),
            local_proxy_addr: *self.local_proxy_addr.lock().expect("local proxy addr"),
            tun_attached,
            metrics: self.metrics.snapshot(),
        }
    }

    pub async fn shutdown(&self) {
        *self.state.lock().expect("state") = RuntimeState::Stopped;
        self.detach_packet_io();
        if let Some(handle) = self.health_task.lock().expect("health").take() {
            handle.abort();
        }
        let proxy = self.local_proxy.lock().expect("local proxy").take();
        *self.local_proxy_addr.lock().expect("local proxy addr") = None;
        if let Some(proxy) = proxy {
            proxy.shutdown().await;
        }
        let slots = std::mem::take(&mut *self.local_inbounds.lock().expect("local inbounds"));
        for slot in slots.into_values() {
            if let InboundState::Running(handle) = slot.state {
                handle.shutdown().await;
            }
        }
    }
}

struct DesiredInbound {
    listen: SocketAddr,
    allow_lan: bool,
    target: crate::routing::PolicyTarget,
}

fn desired_local_inbounds(config: &ClientConfig) -> BTreeMap<String, DesiredInbound> {
    let allow_lan = local_inbounds::local_inbound_allow_lan(config);
    local_inbounds::entries(config)
        .into_iter()
        .filter(|entry| entry.available && entry.config.enabled)
        .filter_map(|entry| {
            let port = entry.config.port?;
            let listen = local_inbounds::bind_addr(port, allow_lan);
            let target = local_inbounds::target_policy_target(&entry.target);
            Some((
                entry.key,
                DesiredInbound {
                    listen,
                    allow_lan,
                    target,
                },
            ))
        })
        .collect()
}

async fn spawn_local_inbounds(
    config: &ClientConfig,
    context: &LocalProxyContext,
) -> BTreeMap<String, InboundSlot> {
    let mut slots = BTreeMap::new();
    for (key, want) in desired_local_inbounds(config) {
        let state = spawn_local_inbound(
            want.listen,
            want.allow_lan,
            want.target.clone(),
            context.clone(),
        )
        .await;
        slots.insert(
            key,
            InboundSlot {
                listen: want.listen,
                target: want.target,
                state,
            },
        );
    }
    slots
}

async fn spawn_local_inbound(
    listen: SocketAddr,
    allow_lan: bool,
    target: crate::routing::PolicyTarget,
    context: LocalProxyContext,
) -> InboundState {
    match local_proxy::spawn_local_inbound(listen, allow_lan, target, context).await {
        Ok(handle) => InboundState::Running(handle),
        Err(error) => InboundState::Failed(format!("{error:#}")),
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
