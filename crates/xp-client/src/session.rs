//! Stateful in-process session manager shared by desktop and mobile shells (ADR 0056).

use crate::config::{
    ClientConfig, ClientIngressConfig, ClientIngressMode, DnsConfig, LimitsConfig,
    SubscriptionConfig, TunConfig, ensure_client_key,
};
use crate::daemon_util::{
    apply_imported_report, prune_empty_groups, prune_invalid_group_selections,
    remap_endpoint_references, usable_endpoints,
};
use crate::local_inbounds;
use crate::local_proxy::{
    SharedVlanDialer, VlanDialerSlot, VlanPriorityCidrs, empty_vlan_dialer_slot,
    empty_vlan_priority_cidrs,
};
use crate::metrics::MetricsSnapshot;
use crate::packet_io::PacketIo;
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode};
use crate::runtime::{ClientRuntime, RuntimeOptions};
use crate::session_view::{SessionView, ViewInputs, build_session_view};
use crate::store;
use crate::subscription;
use crate::vlan::VlanRuntimeStatus;
use crate::vlan::dial::RealHubDialer;
use crate::vlan::manager::{VlanManager, VlanManagerTiming};
use crate::vlan::tcp_dial::VlanDirectDialer;
use crate::vlan_config::{VlanMountPrefs, ensure_vlan_peer_key, vlan_pull_headers};
use anyhow::{Context, Result, ensure};
use ipnet::IpNet;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use xp_proxy_core::vlan_auth::{decode_key_b64, encode_key_b64, public_key_from_seed};
use xp_transport::SocketProtector;

/// Single-process session coordinator owning config persistence and an active `ClientRuntime`.
pub struct ClientSession {
    config_path: PathBuf,
    profile: ResourceProfile,
    config: ClientConfig,
    runtime: Option<ClientRuntime>,
    vlan_manager: Arc<VlanManager>,
    vlan_priority_cidrs: VlanPriorityCidrs,
    vlan_dialer: VlanDialerSlot,
    vlan_peer_seed: Option<[u8; 32]>,
    protector: Option<Arc<dyn SocketProtector>>,
    connected_since: Option<Instant>,
    last_sync_error: Option<String>,
}

impl ClientSession {
    /// Loads an existing `schema_version: 1` document or creates safe terminal defaults.
    pub fn load_or_init(config_path: PathBuf, default_profile: ResourceProfile) -> Result<Self> {
        let mut profile = default_profile;
        let config = if config_path.exists() {
            let mut loaded = ClientConfig::load(&config_path)?;
            if loaded.ingress.is_none() {
                loaded.ingress = Some(ClientIngressConfig::default());
            }
            if loaded.ingress.as_ref().is_some_and(|i| i.low_memory_hard) {
                profile = ResourceProfile::Hard;
            }
            loaded
        } else {
            default_terminal_config(profile)
        };
        let vlan_peer_seed = config
            .vlan_peer_private_key
            .as_deref()
            .and_then(|raw| decode_key_b64(raw).ok());
        let vlan_manager = Arc::new(VlanManager::new(
            Arc::new(RealHubDialer),
            cfg!(target_os = "linux"),
            VlanManagerTiming::default(),
        ));
        vlan_manager.set_peer_seed(vlan_peer_seed);
        vlan_manager.set_bootstrap_dns(config.dns.effective_bootstrap_addr().ok(), true);
        if let Some(vlans) = config
            .projection
            .as_ref()
            .and_then(|p| p.virtual_lans.as_deref())
        {
            vlan_manager.update_topology(
                vlans,
                &config.endpoints,
                &config.vlan_mounts,
                config.vlan_default_enabled(),
            );
        }
        Ok(Self {
            config_path,
            profile,
            config,
            runtime: None,
            vlan_manager,
            vlan_priority_cidrs: empty_vlan_priority_cidrs(),
            vlan_dialer: empty_vlan_dialer_slot(),
            vlan_peer_seed,
            protector: None,
            connected_since: None,
            last_sync_error: None,
        })
    }

    pub fn vlan_manager(&self) -> &Arc<VlanManager> {
        &self.vlan_manager
    }

    #[cfg(test)]
    pub(crate) fn set_vlan_manager_for_test(&mut self, mgr: Arc<VlanManager>) {
        self.vlan_manager = mgr;
    }

    pub fn vlan_statuses(&self) -> Vec<VlanRuntimeStatus> {
        self.vlan_manager.statuses()
    }

    /// Injects a platform-managed Ed25519 seed (e.g. from macOS Keychain) without writing it
    /// into `config.json`.
    pub fn set_vlan_peer_seed(&mut self, seed: [u8; 32]) {
        self.vlan_peer_seed = Some(seed);
        self.vlan_manager.set_peer_seed(Some(seed));
    }

    /// Generates and persists a `config.json` Ed25519 seed when none is configured.
    pub fn ensure_config_vlan_peer_key(&mut self) -> Result<[u8; 32]> {
        let mut candidate = self.config.clone();
        let seed = ensure_vlan_peer_key(&mut candidate)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        self.set_vlan_peer_seed(seed);
        Ok(seed)
    }

    pub fn attach_vlan_packet_io<P>(&self, vlan_id: &str, io: P) -> Result<()>
    where
        P: PacketIo + Send + 'static,
    {
        self.vlan_manager.attach_packet_io(vlan_id, io)
    }

    pub fn set_vlan_priority_cidrs(&self, cidrs: Vec<IpNet>) {
        self.vlan_priority_cidrs.store(Arc::new(cidrs));
    }

    pub fn vlan_priority_cidrs(&self) -> Vec<IpNet> {
        self.vlan_priority_cidrs.load().as_ref().clone()
    }

    /// Sets or clears the optional userspace TCP dialer used by `local_proxy` for VLAN CIDRs.
    pub fn set_vlan_tcp_dialer(&self, dialer: Option<Arc<dyn VlanDirectDialer>>) {
        self.vlan_dialer
            .store(dialer.map(|d| Arc::new(SharedVlanDialer(d))));
    }

    pub fn vlan_peer_public_key(&self) -> Option<String> {
        let seed = self.vlan_peer_seed.as_ref()?;
        let pubkey = public_key_from_seed(seed).ok()?;
        Some(encode_key_b64(&pubkey))
    }

    /// Atomically unmounts conflicting subnet toggles and mounts `(target_vlan_id, target_cidr)`.
    pub fn swap_vlan_subnet_mount(
        &mut self,
        target_vlan_id: &str,
        target_cidr: &str,
        unmount_conflicts: &[(String, String)],
    ) -> Result<()> {
        let mut candidate = self.config.clone();
        for (conflict_vlan, conflict_cidr) in unmount_conflicts {
            candidate
                .vlan_mounts
                .entry(conflict_vlan.clone())
                .or_default()
                .mounted_subnets
                .insert(conflict_cidr.clone(), false);
        }
        candidate
            .vlan_mounts
            .entry(target_vlan_id.to_owned())
            .or_default()
            .mounted_subnets
            .insert(target_cidr.to_owned(), true);
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        Ok(())
    }

    /// Restores a previous `vlan_mounts` map (used to roll back failed host reconciliations).
    pub fn restore_vlan_mounts(&mut self, mounts: BTreeMap<String, VlanMountPrefs>) -> Result<()> {
        let mut candidate = self.config.clone();
        candidate.vlan_mounts = mounts;
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        self.sync_vlan_manager();
        Ok(())
    }

    pub fn detach_vlan_packet_io(&self, vlan_id: &str) {
        self.vlan_manager.detach_packet_io(vlan_id);
    }

    /// Persists a Virtual LAN enable toggle and immediately reconciles the sibling manager.
    pub fn set_vlan_enabled(&mut self, vlan_id: &str, enabled: bool) -> Result<()> {
        let mut candidate = self.config.clone();
        candidate
            .vlan_mounts
            .entry(vlan_id.to_owned())
            .or_default()
            .enabled = enabled;
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        self.sync_vlan_manager();
        Ok(())
    }

    /// Persists one remote subnet route mount toggle for `vlan_id`.
    pub fn set_vlan_subnet_mounted(
        &mut self,
        vlan_id: &str,
        cidr: &str,
        mounted: bool,
    ) -> Result<()> {
        let mut candidate = self.config.clone();
        candidate
            .vlan_mounts
            .entry(vlan_id.to_owned())
            .or_default()
            .mounted_subnets
            .insert(cidr.to_owned(), mounted);
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        Ok(())
    }

    fn sync_vlan_manager(&self) {
        let vlans = self
            .config
            .projection
            .as_ref()
            .and_then(|p| p.virtual_lans.as_deref())
            .unwrap_or(&[]);
        self.vlan_manager
            .set_bootstrap_dns(self.config.dns.effective_bootstrap_addr().ok(), true);
        self.vlan_manager.update_topology(
            vlans,
            &self.config.endpoints,
            &self.config.vlan_mounts,
            self.config.vlan_default_enabled(),
        );
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn profile(&self) -> ResourceProfile {
        self.profile
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    pub fn is_connected(&self) -> bool {
        self.runtime.is_some()
    }

    pub fn mixed_listen(&self) -> std::net::SocketAddr {
        self.config
            .ingress
            .as_ref()
            .unwrap_or(&ClientIngressConfig::default())
            .mixed_listen
    }

    pub fn mixed_listen_allow_lan(&self) -> bool {
        self.config
            .ingress
            .as_ref()
            .is_some_and(|ingress| ingress.mixed_listen_allow_lan)
    }

    pub fn mixed_bind_addr(&self) -> std::net::SocketAddr {
        local_inbounds::mixed_listen_bind_addr(&self.config)
    }

    pub fn active_local_proxy_addr(&self) -> Option<std::net::SocketAddr> {
        self.runtime
            .as_ref()
            .and_then(ClientRuntime::local_proxy_addr)
    }

    /// Starts the embedded runtime using the configured ingress mode and optional protector.
    pub async fn connect(&mut self, protector: Option<Arc<dyn SocketProtector>>) -> Result<()> {
        if self.runtime.is_some() {
            self.disconnect().await;
        }
        let ingress = self.config.ingress.clone().unwrap_or_default();
        let listen = match ingress.mode {
            ClientIngressMode::SystemProxy => Some(self.mixed_bind_addr()),
            ClientIngressMode::Tun => None,
        };
        let options = RuntimeOptions {
            profile: self.profile,
            protector: protector.clone(),
            local_proxy_listen: listen,
            vlan_priority_cidrs: Some(Arc::clone(&self.vlan_priority_cidrs)),
            vlan_tcp_dialer: Some(Arc::clone(&self.vlan_dialer)),
        };
        let runtime = ClientRuntime::start(&self.config, options).await?;
        self.protector = protector.clone();
        self.vlan_manager.notify_network_changed(protector);
        self.connected_since = Some(Instant::now());
        self.runtime = Some(runtime);
        Ok(())
    }

    /// Stops the active runtime and clears connection timing.
    pub async fn disconnect(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown().await;
        }
        self.connected_since = None;
    }

    /// Attaches a platform `PacketIo` handle (Android `tunFd` or macOS `utun`) to the runtime.
    pub fn attach_packet_io<P>(&self, io: P) -> Result<()>
    where
        P: PacketIo + Send + 'static,
    {
        let runtime = self
            .runtime
            .as_ref()
            .context("runtime must be started before attaching PacketIo")?;
        runtime.attach_packet_io(io, &self.config.tun, &self.config)
    }

    pub fn detach_packet_io(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.detach_packet_io();
        }
    }

    /// Attaches a pre-bound loopback mixed proxy listener to the active runtime.
    pub fn attach_local_proxy(
        &self,
        listener: std::net::TcpListener,
    ) -> Result<std::net::SocketAddr> {
        let runtime = self
            .runtime
            .as_ref()
            .context("runtime must be started before attaching local proxy")?;
        runtime.attach_local_proxy(listener)
    }

    /// Immediately evicts cached DNS answers and active transport pools if connected.
    pub async fn reset_pools(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.reset_pools().await;
        }
    }

    /// Updates outbound protection and rebuilds pools after Wi-Fi/cellular roaming or wake.
    pub async fn notify_network_changed(
        &mut self,
        protector: Option<Arc<dyn SocketProtector>>,
    ) -> Result<()> {
        if let Some(runtime) = &self.runtime {
            runtime
                .notify_network_changed(&self.config, protector.clone())
                .await?;
        }
        self.vlan_manager.notify_network_changed(protector.clone());
        self.protector = protector;
        Ok(())
    }

    /// Switches routing mode, persists atomically, and hot-reloads the running snapshot.
    pub async fn set_routing_mode(&mut self, mode: RoutingMode) -> Result<()> {
        let prev = self.config.routing.mode;
        let mut candidate = self.config.clone();
        candidate.routing.mode = mode;
        self.commit_config(candidate).await?;
        crate::client_log::info(format!("routing mode changed: {prev:?} -> {mode:?}"));
        Ok(())
    }

    /// Persists a manual selection for a `Select` policy group (including `GLOBAL`).
    pub async fn select_group_member(&mut self, group_name: &str, member: &str) -> Result<()> {
        let mut candidate = self.config.clone();
        let resolved_member = candidate
            .endpoints
            .iter()
            .find(|ep| ep.id == member || ep.name == member)
            .map(|ep| ep.id.clone())
            .unwrap_or_else(|| member.to_owned());
        candidate
            .routing
            .group_selections
            .insert(group_name.to_owned(), resolved_member.clone());
        if group_name == "GLOBAL" {
            let is_endpoint = candidate
                .endpoints
                .iter()
                .any(|ep| ep.id == resolved_member);
            if is_endpoint {
                candidate.selected = resolved_member;
            } else {
                candidate.selected.clear();
            }
        }
        self.commit_config(candidate).await?;
        crate::client_log::info(format!(
            "group selection updated: '{group_name}' -> '{member}'"
        ));
        Ok(())
    }

    /// Locks a dynamic policy group onto `member` while keeping dry-run probing active.
    pub async fn lock_group_member(&mut self, group_name: &str, member: &str) -> Result<()> {
        let mut candidate = self.config.clone();
        let resolved_member = candidate
            .endpoints
            .iter()
            .find(|ep| ep.id == member || ep.name == member)
            .map(|ep| ep.id.clone())
            .unwrap_or_else(|| member.to_owned());
        candidate
            .routing
            .group_locks
            .insert(group_name.to_owned(), resolved_member);
        self.commit_config(candidate).await?;
        crate::client_log::info(format!(
            "group '{group_name}' locked to '{member}' (dry-run fallback enabled)"
        ));
        Ok(())
    }

    /// Locks a dynamic policy group onto its currently active member, returning its display label.
    pub async fn lock_group_current(&mut self, group_name: &str) -> Result<String> {
        use crate::policy_groups::{GroupMember, PolicyContext, PolicyEndpoint};
        let live_snapshot = self.runtime.as_ref().map(|rt| rt.dispatcher().snapshot());
        let offline = if live_snapshot.is_none() {
            let policy_endpoints: Vec<PolicyEndpoint> = self
                .config
                .endpoints
                .iter()
                .map(|ep| PolicyEndpoint {
                    id: ep.id.clone(),
                    name: ep.name.clone(),
                })
                .collect();
            let selected_id = self.config.effective_selected_id();
            let ctx = PolicyContext {
                endpoints: &policy_endpoints,
                selected_endpoint: (!selected_id.is_empty()).then_some(selected_id.as_str()),
                legacy_server: self.config.server.is_some(),
            };
            Some(
                self.config
                    .routing
                    .compile_with_context(self.profile.max_rules(), ctx)?,
            )
        } else {
            None
        };
        let compiled = live_snapshot
            .as_deref()
            .map(|snapshot| &snapshot.rules.groups)
            .or_else(|| offline.as_ref().map(|rules| &rules.groups))
            .context("routing policy unavailable")?;
        let member = compiled
            .chosen_member_readonly(group_name)
            .with_context(|| format!("group '{group_name}' has no active member to lock"))?;
        let (raw_id, label) = match member {
            GroupMember::Direct => ("DIRECT".to_owned(), "DIRECT".to_owned()),
            GroupMember::Reject => ("REJECT".to_owned(), "REJECT".to_owned()),
            GroupMember::Proxy => ("PROXY".to_owned(), "PROXY".to_owned()),
            GroupMember::Group(name) => (name.clone(), name),
            GroupMember::Endpoint(id) => {
                let name = self
                    .config
                    .endpoints
                    .iter()
                    .find(|ep| ep.id == id)
                    .map(|ep| ep.name.clone())
                    .unwrap_or_else(|| id.clone());
                (id, name)
            }
        };
        drop(live_snapshot);
        self.lock_group_member(group_name, &raw_id).await?;
        Ok(label)
    }

    /// Releases any manual lock on `group_name`, resuming automatic selection.
    pub async fn unlock_group(&mut self, group_name: &str) -> Result<()> {
        let mut candidate = self.config.clone();
        if candidate.routing.group_locks.remove(group_name).is_some() {
            self.commit_config(candidate).await?;
            crate::client_log::info(format!(
                "group '{group_name}' unlocked (auto-selection resumed)"
            ));
        }
        Ok(())
    }

    /// Strictly validates and applies raw Mihomo local rule lines without losing comments.
    pub async fn save_local_rules_raw(&mut self, raw_text: &str) -> Result<usize> {
        let mut candidate = self.config.clone();
        candidate.routing.rules = raw_text
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect();
        let count = candidate
            .routing
            .rules
            .iter()
            .filter(|line| {
                let t = line.trim();
                !t.is_empty() && !t.starts_with('#')
            })
            .count();
        self.commit_config(candidate).await?;
        crate::client_log::info(format!("local rules updated: count={count}"));
        Ok(count)
    }

    pub fn ingress_config(&self) -> ClientIngressConfig {
        self.config.ingress.clone().unwrap_or_default()
    }

    fn local_inbound_entry(&self, key: &str) -> Result<local_inbounds::LocalInboundEntry> {
        local_inbounds::find_entry(&self.config, key)
            .with_context(|| format!("unknown local inbound entry '{key}'"))
    }

    /// Enables or disables one local inbound entry; first enable allocates a port.
    pub async fn set_local_inbound_enabled(&mut self, key: &str, enabled: bool) -> Result<()> {
        let entry = self.local_inbound_entry(key)?;
        let mut candidate = self.config.clone();
        let allocated = if enabled && entry.config.port.is_none() {
            Some(local_inbounds::allocate_port(&candidate, None)?)
        } else {
            None
        };
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        let stored = local_inbounds::ensure_config(ingress, &entry);
        stored.enabled = enabled;
        if let Some(port) = allocated {
            stored.port = Some(port);
        }
        let assigned_port = stored.port;
        self.commit_config(candidate).await?;
        crate::client_log::info(format!(
            "local inbound '{key}' {} (port={:?})",
            if enabled { "enabled" } else { "disabled" },
            assigned_port
        ));
        Ok(())
    }

    /// Edits one local inbound port; invalid or occupied ports keep the previous value.
    pub async fn set_local_inbound_port(&mut self, key: &str, port: u16) -> Result<()> {
        let entry = self.local_inbound_entry(key)?;
        let mut candidate = self.config.clone();
        if entry.config.port != Some(port) {
            local_inbounds::validate_port(&candidate, key, port, true)?;
        }
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        local_inbounds::ensure_config(ingress, &entry).port = Some(port);
        self.commit_config(candidate).await?;
        crate::client_log::info(format!("local inbound '{key}' port updated to {port}"));
        Ok(())
    }

    /// Picks and applies a new available port for one local inbound entry.
    pub async fn randomize_local_inbound_port(&mut self, key: &str) -> Result<u16> {
        let entry = self.local_inbound_entry(key)?;
        let port = local_inbounds::allocate_port(&self.config, None)?;
        local_inbounds::validate_port(&self.config, key, port, true)?;
        let mut candidate = self.config.clone();
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        local_inbounds::ensure_config(ingress, &entry).port = Some(port);
        self.commit_config(candidate).await?;
        crate::client_log::info(format!("local inbound '{key}' randomized port to {port}"));
        Ok(port)
    }

    /// Enables or disables LAN sharing for every local inbound listener.
    pub async fn set_local_inbound_allow_lan(&mut self, allow_lan: bool) -> Result<()> {
        let mut candidate = self.config.clone();
        let ingress = candidate
            .ingress
            .get_or_insert_with(ClientIngressConfig::default);
        ingress.local_inbound_allow_lan = allow_lan;
        self.commit_config(candidate).await?;
        crate::client_log::info(format!(
            "local inbound LAN sharing {}",
            if allow_lan { "enabled" } else { "disabled" }
        ));
        Ok(())
    }

    /// Updates optional terminal shell preferences atomically without restarting the runtime.
    pub fn update_ingress_prefs<F>(&mut self, edit: F) -> Result<()>
    where
        F: FnOnce(&mut ClientIngressConfig),
    {
        let mut candidate = self.config.clone();
        let mut ingress = candidate.ingress.unwrap_or_default();
        edit(&mut ingress);
        candidate.ingress = Some(ingress);
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        Ok(())
    }

    /// Switches `ResourceProfile` (`soft`/`hard`), persisting and restarting active runtime.
    pub async fn set_resource_profile(&mut self, profile: ResourceProfile) -> Result<()> {
        let mut candidate = self.config.clone();
        let mut ingress = candidate.ingress.unwrap_or_default();
        ingress.low_memory_hard = profile == ResourceProfile::Hard;
        candidate.ingress = Some(ingress);
        candidate.validate_with(profile)?;
        store::save(&self.config_path, &candidate)?;
        self.profile = profile;
        self.config = candidate;
        if self.runtime.is_some() {
            let protector = self.protector.clone();
            self.disconnect().await;
            self.connect(protector).await?;
        }
        Ok(())
    }

    /// Updates terminal ingress mode (`SystemProxy` or `Tun`) and saves atomically.
    pub async fn set_ingress_mode(&mut self, mode: ClientIngressMode) -> Result<()> {
        let mut candidate = self.config.clone();
        let mut ingress = candidate.ingress.unwrap_or_default();
        ingress.mode = mode;
        candidate.ingress = Some(ingress);
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        Ok(())
    }

    /// Updates Android per-app exclusion list and saves atomically.
    pub async fn set_disallowed_apps(&mut self, apps: Vec<String>) -> Result<()> {
        let mut candidate = self.config.clone();
        let mut ingress = candidate.ingress.unwrap_or_default();
        ingress.disallowed_apps = apps;
        candidate.ingress = Some(ingress);
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        self.config = candidate;
        Ok(())
    }

    /// Imports a URL (`http://`/`https://`), Mihomo YAML, `/xp-client` projection, or URI list.
    pub async fn import_text_or_url(&mut self, input: &str) -> Result<usize> {
        self.import_text_or_url_inner(input, false).await
    }

    #[cfg(test)]
    pub(crate) async fn import_text_or_url_offline(&mut self, input: &str) -> Result<usize> {
        self.import_text_or_url_inner(input, true).await
    }

    async fn import_text_or_url_inner(
        &mut self,
        input: &str,
        skip_builtin_external_fetch: bool,
    ) -> Result<usize> {
        let trimmed = input.trim();
        ensure!(!trimmed.is_empty(), "subscription input is empty");
        let result = self
            .import_inner(trimmed, skip_builtin_external_fetch)
            .await;
        match result {
            Ok(count) => {
                self.last_sync_error = None;
                let kind = if self.config.projection.is_some() {
                    "xp-client"
                } else {
                    "subscription"
                };
                crate::client_log::info(format!(
                    "subscription imported: kind={kind} endpoints={count} groups={} \
                     providers={} mode={:?}",
                    self.config.routing.proxy_groups.len(),
                    self.config.routing.rule_providers.len(),
                    self.config.routing.mode,
                ));
                Ok(count)
            }
            Err(error) => {
                crate::client_log::warn(format!("subscription import failed: {error:#}"));
                self.last_sync_error = Some(format!("{error:#}"));
                Err(error)
            }
        }
    }

    /// Refreshes the configured subscription URL using `no_proxy` and the active protector.
    pub async fn refresh_subscription(&mut self) -> Result<usize> {
        let url = self
            .config
            .subscription
            .as_ref()
            .map(|sub| sub.url.clone())
            .context("no subscription URL configured")?;
        self.import_text_or_url(&url).await
    }

    async fn import_inner(
        &mut self,
        trimmed: &str,
        skip_builtin_external_fetch: bool,
    ) -> Result<usize> {
        let mut candidate = self.config.clone();
        let client_key = ensure_client_key(&mut candidate)?;
        let mut fetch_options = self
            .runtime
            .as_ref()
            .map(ClientRuntime::fetch_options)
            .unwrap_or_else(|| crate::fetch::FetchOptions {
                protector: self.protector.clone(),
                dns_upstream: candidate.dns.effective_bootstrap_addr().ok(),
                skip_builtin_external_fetch: false,
            });
        fetch_options.skip_builtin_external_fetch = skip_builtin_external_fetch;
        let headers = self.pull_headers();
        let (source_url, body) =
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let text = crate::fetch::fetch_text_with_options(trimmed, &headers, &fetch_options)
                    .await
                    .context("fetch subscription")?;
                (Some(trimmed.to_owned()), text)
            } else {
                (None, trimmed.to_owned())
            };

        let report = subscription::import_text_resolved_with_options(
            &body,
            &client_key,
            &headers,
            &fetch_options,
        )
        .await?;
        let authoritative = report.policy.is_some();
        let (endpoints, _skipped) = apply_imported_report(&mut candidate, report);
        let (usable, _dropped) = if authoritative {
            (endpoints, Vec::new())
        } else {
            usable_endpoints(&candidate, endpoints)
        };
        if !authoritative && usable.is_empty() {
            anyhow::bail!("subscription yielded no supported endpoints");
        }
        let old_endpoints = std::mem::replace(&mut candidate.endpoints, usable);

        remap_endpoint_references(&mut candidate, &old_endpoints);
        prune_empty_groups(&mut candidate);
        prune_invalid_group_selections(&mut candidate);

        if authoritative && candidate.endpoints.is_empty() {
            candidate.selected.clear();
        } else if candidate.selected.is_empty()
            || !candidate
                .endpoints
                .iter()
                .any(|ep| ep.id == candidate.selected)
        {
            let preferred = candidate
                .projection
                .as_ref()
                .map(|p| p.preferred_selected.as_str())
                .filter(|id| !id.is_empty() && candidate.endpoints.iter().any(|ep| ep.id == *id));
            candidate.selected = preferred
                .map(str::to_owned)
                .or_else(|| candidate.endpoints.first().map(|ep| ep.id.clone()))
                .unwrap_or_default();
        }

        if let Some(url) = source_url {
            let interval_secs = candidate
                .subscription
                .as_ref()
                .and_then(|s| s.interval_secs);
            candidate.subscription = Some(SubscriptionConfig {
                url,
                updated_at: crate::refresh::now_stamp(),
                interval_secs,
            });
        }

        let imported = candidate.endpoints.len();
        candidate.validate_with(self.profile)?;

        // Authoritative empty projection persists first, then stops the runtime (REQ-MC-EMPTY).
        if authoritative && candidate.endpoints.is_empty() {
            store::save(&self.config_path, &candidate)?;
            self.config = candidate;
            self.sync_vlan_manager();
            self.disconnect().await;
            return Ok(0);
        }
        store::save(&self.config_path, &candidate)?;
        if let Some(runtime) = &self.runtime
            && let Err(error) = runtime.reload(&candidate).await
        {
            let _ = store::save(&self.config_path, &self.config);
            return Err(error);
        }
        self.config = candidate;
        self.sync_vlan_manager();
        Ok(imported)
    }

    async fn commit_config(&mut self, candidate: ClientConfig) -> Result<()> {
        candidate.validate_with(self.profile)?;
        store::save(&self.config_path, &candidate)?;
        if let Some(runtime) = &self.runtime
            && let Err(error) = runtime.reload(&candidate).await
        {
            let _ = store::save(&self.config_path, &self.config);
            return Err(error);
        }
        self.config = candidate;
        Ok(())
    }

    fn pull_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![(
            "x-xp-client-version".to_owned(),
            crate::version().to_owned(),
        )];
        if let Ok(device_id) = store::ensure_device_id(&self.config_path) {
            headers.push(("x-xp-client-device".to_owned(), device_id));
        }
        if let Some(seed) = &self.vlan_peer_seed
            && let Ok(extra) = vlan_pull_headers(seed, self.config.vlan_peer_name.as_deref())
        {
            headers.extend(extra);
        }
        headers
    }

    /// Produces a credential-free UI view snapshot from current config and live runtime.
    pub fn snapshot_view(&self, connecting: bool) -> SessionView {
        let live_snapshot = self.runtime.as_ref().map(|rt| rt.dispatcher().snapshot());
        let live_routing = live_snapshot.as_deref().map(|snapshot| &snapshot.rules);
        let health_arc = live_routing.map(|rules| rules.groups.health());
        let metrics = match &self.runtime {
            Some(runtime) => runtime.metrics().snapshot(),
            None => zero_metrics(),
        };
        let connected_seconds = self
            .connected_since
            .map(|start| start.elapsed().as_secs())
            .unwrap_or(0);
        let vlan_statuses = self.vlan_manager.statuses();
        let vlan_peer_public_key = self.vlan_peer_public_key();
        let local_inbound_statuses = self
            .runtime
            .as_ref()
            .map(ClientRuntime::local_inbound_statuses)
            .unwrap_or_default();
        build_session_view(ViewInputs {
            config: &self.config,
            profile: self.profile,
            connected: self.runtime.is_some(),
            connecting,
            connected_seconds,
            live_routing,
            health: health_arc.as_deref(),
            last_sync_error: self.last_sync_error.as_deref(),
            metrics,
            vlan_statuses: &vlan_statuses,
            vlan_peer_public_key: vlan_peer_public_key.as_deref(),
            local_inbound_statuses: &local_inbound_statuses,
        })
    }
}

fn default_terminal_config(profile: ResourceProfile) -> ClientConfig {
    let limits = match profile {
        ResourceProfile::Soft => LimitsConfig {
            max_connections: 1024,
            tcp_buffer_kib: 64,
        },
        ResourceProfile::Hard => LimitsConfig {
            max_connections: 256,
            tcp_buffer_kib: 16,
        },
    };
    ClientConfig {
        schema_version: 1,
        wan_iface: None,
        tun: TunConfig {
            name: "xp0".to_owned(),
            mtu: 1420,
        },
        limits,
        dns: DnsConfig {
            upstream: "1.1.1.1:53".to_owned(),
            bootstrap_upstream: Some("223.5.5.5:53".to_owned()),
            cache_entries: match profile {
                ResourceProfile::Soft => 4096,
                ResourceProfile::Hard => 512,
            },
        },
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: BTreeMap::new(),
        ingress: Some(ClientIngressConfig::default()),
        routing: RoutingConfig {
            mode: RoutingMode::Rule,
            ..RoutingConfig::default()
        },
    }
}

fn zero_metrics() -> MetricsSnapshot {
    MetricsSnapshot {
        uptime_seconds: 0,
        connections_active: 0,
        connections_total: 0,
        bytes_from_lan: 0,
        bytes_to_lan: 0,
        dns_queries: 0,
        dns_dropped: 0,
        bytes_from_flow: 0,
        packets_from_lan: 0,
        packets_to_lan: 0,
        syns_seen: 0,
        direct_flows: 0,
        proxy_flows: 0,
        rejected_flows: 0,
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

#[path = "session_system_proxy.rs"]
mod system_proxy;

#[cfg(test)]
#[path = "local_inbound_session_tests.rs"]
mod local_inbound_tests;
