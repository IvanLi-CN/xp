//! macOS Virtual LAN host coordinator managing Keychain identity, helper `utun` sessions,
//! 3-phase unmount-before-mount route reconciliation, overlap guards, and EOF cleanup.

use crate::keychain::{KEYCHAIN_SERVICE, MacosKeychain, load_or_create_vlan_peer_seed};
use crate::net_route;
use crate::system_proxy::{CommandRunner, MacosSystemProxyManager, OsCommandRunner};
use crate::tun_helper::{TunHelperClient, TunHelperVlanClient};
use crate::vlan_route::{VlanInterfaceConfig, VlanMountPlan, compute_vlan_mount_plan};
use anyhow::{Context, Result, bail};
use ipnet::IpNet;
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use xp_client::config::ProjectedVirtualLan;
use xp_client::session::ClientSession;
use xp_client::unix_packet_io::UtunPacketIo;
use xp_client::vlan::manager::VlanManager;
use xp_client::vlan::{UnmountReason, VlanEvent, VlanStatusKind};
use xp_client::vlan_config::ensure_subnet_export_allowed_for;
use xp_client_ui::platform::VlanHostOverlay;
use xp_proxy_core::socket_protect::IfIndexSocketProtector;
use xp_transport::SocketProtector;

type SubnetProvider = Arc<dyn Fn() -> Vec<IpNet> + Send + Sync>;
type UplinkState = (String, u32, Option<IpAddr>, Arc<IfIndexSocketProtector>);

struct ActiveVlanHandle {
    client: TunHelperVlanClient,
    utun_name: String,
    owned_routes: Vec<String>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct VlanHostState {
    peer_public_key: Option<String>,
    key_error: Option<String>,
    global_tun_active: bool,
    physical_subnets: Vec<IpNet>,
    active_vlans: BTreeMap<String, ActiveVlanHandle>,
    last_plan: VlanMountPlan,
    vlan_errors: BTreeMap<String, String>,
    uplink_protector: Option<UplinkState>,
    protector_fail_reason: Option<String>,
    notify_ui: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Coordinates macOS Virtual LAN `utun` lifecycles independently of public `ClientRuntime`.
pub struct MacosVlanHost {
    helper_socket: PathBuf,
    proxy_mgr: Arc<MacosSystemProxyManager>,
    sandbox_host: bool,
    allow_subnet_export: bool,
    runner: Arc<dyn CommandRunner>,
    subnet_provider: SubnetProvider,
    rt: tokio::runtime::Handle,
    state: Arc<Mutex<VlanHostState>>,
}

impl MacosVlanHost {
    pub fn new(
        helper_socket: PathBuf,
        proxy_mgr: Arc<MacosSystemProxyManager>,
        sandbox_host: bool,
        rt: tokio::runtime::Handle,
    ) -> Self {
        Self::with_providers(
            helper_socket,
            proxy_mgr,
            sandbox_host,
            Arc::new(OsCommandRunner),
            Arc::new(net_route::detect_physical_subnets),
            rt,
        )
    }

    pub fn with_providers(
        helper_socket: PathBuf,
        proxy_mgr: Arc<MacosSystemProxyManager>,
        sandbox_host: bool,
        runner: Arc<dyn CommandRunner>,
        subnet_provider: SubnetProvider,
        rt: tokio::runtime::Handle,
    ) -> Self {
        Self {
            helper_socket,
            proxy_mgr,
            sandbox_host,
            allow_subnet_export: false,
            runner,
            subnet_provider,
            rt,
            state: Arc::new(Mutex::new(VlanHostState::default())),
        }
    }

    pub fn set_notify_ui(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.state.lock().expect("vlan_host state").notify_ui = Some(cb);
    }

    /// Loads or creates the device Ed25519 seed. Production mode strictly uses macOS Keychain
    /// and fails closed on locked/corrupt entries; config fallback is restricted to custom/sandbox.
    pub fn init_peer_key(
        &self,
        session: &mut ClientSession,
        allow_config_fallback: bool,
    ) -> Result<()> {
        if allow_config_fallback {
            session.ensure_config_vlan_peer_key()?;
            let mut st = self.state.lock().expect("vlan_host state");
            st.peer_public_key = session.vlan_peer_public_key();
            st.key_error = None;
            return Ok(());
        }
        let kc = MacosKeychain::new(KEYCHAIN_SERVICE, Arc::clone(&self.runner));
        match load_or_create_vlan_peer_seed(&kc) {
            Ok(seed) => {
                session.set_vlan_peer_seed(seed);
                let mut st = self.state.lock().expect("vlan_host state");
                st.peer_public_key = session.vlan_peer_public_key();
                st.key_error = None;
                Ok(())
            }
            Err(err) => {
                let msg = format!("{err:#}");
                let mut st = self.state.lock().expect("vlan_host state");
                st.key_error = Some(msg);
                st.peer_public_key = None;
                Err(err)
            }
        }
    }

    /// Updates whether the global proxy `TUN Mode` is active (guarding `10.0.0.0/30`).
    pub fn set_global_tun_active(&self, session: &mut ClientSession, active: bool) -> Result<()> {
        self.state
            .lock()
            .expect("vlan_host state")
            .global_tun_active = active;
        self.reconcile(session)
    }

    /// Marks global TUN active state without holding `session` (caller reconciles asynchronously).
    pub fn set_global_tun_flag(&self, active: bool) {
        self.state
            .lock()
            .expect("vlan_host state")
            .global_tun_active = active;
    }

    /// Re-checks host physical subnets and reconciles only when the connected subnet set changed.
    pub fn refresh_physical_subnets(&self, session: &mut ClientSession) -> Result<bool> {
        let next = (self.subnet_provider)();
        let changed = {
            let mut st = self.state.lock().expect("vlan_host state");
            if st.physical_subnets == next {
                false
            } else {
                st.physical_subnets = next;
                true
            }
        };
        if changed {
            self.reconcile(session)?;
            self.fire_notify();
        }
        Ok(changed)
    }

    /// Performs a strict 3-phase reconciliation: unmount/delete first, open/add second, then
    /// update `local_proxy` priority CIDRs and live system-proxy bypass domains.
    pub fn reconcile(&self, session: &mut ClientSession) -> Result<()> {
        let physical_subnets = (self.subnet_provider)();
        let statuses = session.vlan_statuses();
        let (global_tun_active, key_error) = {
            let mut st = self.state.lock().expect("vlan_host state");
            st.physical_subnets = physical_subnets.clone();
            (st.global_tun_active, st.key_error.clone())
        };
        let plan = compute_vlan_mount_plan(
            session.config(),
            &statuses,
            &physical_subnets,
            global_tun_active,
        );

        if self.sandbox_host {
            session.set_vlan_priority_cidrs(plan.priority_cidrs.clone());
            let mut st = self.state.lock().expect("vlan_host state");
            st.last_plan = plan;
            return Ok(());
        }

        let projected: BTreeMap<String, ProjectedVirtualLan> = session
            .config()
            .projection
            .as_ref()
            .and_then(|p| p.virtual_lans.as_deref())
            .unwrap_or(&[])
            .iter()
            .map(|v| (v.vlan_id.clone(), v.clone()))
            .collect();
        let status_map: BTreeMap<String, VlanStatusKind> = statuses
            .into_iter()
            .map(|s| (s.vlan_id, s.status))
            .collect();

        let any_enabled = projected
            .keys()
            .any(|id| session.config().vlan_is_enabled(id));
        if any_enabled && let Some(msg) = key_error {
            bail!("Keychain 不可用，已阻断虚拟局域网挂载：{msg}");
        }

        let mut keep_open: BTreeSet<String> = BTreeSet::new();
        let mut to_open: Vec<(ProjectedVirtualLan, Vec<String>)> = Vec::new();
        let mut vlan_errors = BTreeMap::new();
        for (vlan_id, vlan) in &projected {
            let enabled = session.config().vlan_is_enabled(vlan_id);
            let has_hub = !vlan
                .dialable_hub_endpoints(&session.config().endpoints)
                .is_empty();
            let status = status_map.get(vlan_id).copied();
            if !enabled || !has_hub || matches!(status, Some(VlanStatusKind::Revoked)) {
                continue;
            }
            if matches!(status, Some(VlanStatusKind::BannedBackoff)) {
                // Keep helper `utun` alive during backoff while removing all kernel routes.
                keep_open.insert(vlan_id.clone());
                continue;
            }
            if let Err(err) =
                ensure_subnet_export_allowed_for(self.allow_subnet_export, &vlan.exported_subnets)
            {
                vlan_errors.insert(vlan_id.clone(), format!("{err:#}"));
                continue;
            }
            keep_open.insert(vlan_id.clone());
            let desired = plan
                .per_vlan_routes
                .get(vlan_id)
                .cloned()
                .unwrap_or_default();
            if !self
                .state
                .lock()
                .expect("vlan_host state")
                .active_vlans
                .contains_key(vlan_id)
            {
                to_open.push((vlan.clone(), desired));
            }
        }

        // Phase A: close removed/disabled/revoked VLANs and delete withdrawn routes BEFORE adds.
        let to_close: Vec<ActiveVlanHandle> = {
            let mut st = self.state.lock().expect("vlan_host state");
            let drop_ids: Vec<String> = st
                .active_vlans
                .keys()
                .filter(|id| !keep_open.contains(*id))
                .cloned()
                .collect();
            drop_ids
                .into_iter()
                .filter_map(|id| {
                    session.detach_vlan_packet_io(&id);
                    st.active_vlans.remove(&id)
                })
                .collect()
        };
        for handle in to_close {
            close_vlan_handle(handle);
        }

        let mut first_err: Option<anyhow::Error> = None;
        let shrink_targets: Vec<(String, Vec<String>)> = {
            let st = self.state.lock().expect("vlan_host state");
            st.active_vlans
                .iter()
                .filter_map(|(id, h)| {
                    let desired = plan.per_vlan_routes.get(id).cloned().unwrap_or_default();
                    let desired_set: BTreeSet<&str> = desired.iter().map(String::as_str).collect();
                    let has_removed = h
                        .owned_routes
                        .iter()
                        .any(|r| !desired_set.contains(r.as_str()));
                    if has_removed {
                        let intersection: Vec<String> = h
                            .owned_routes
                            .iter()
                            .filter(|r| desired_set.contains(r.as_str()))
                            .cloned()
                            .collect();
                        Some((id.clone(), intersection))
                    } else {
                        None
                    }
                })
                .collect()
        };
        for (vlan_id, reduced) in shrink_targets {
            if let Err(err) = self.sync_active_routes(&vlan_id, reduced) {
                vlan_errors.insert(vlan_id, format!("{err:#}"));
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        // Refresh uplink SocketProtector only on initial setup or when uplink/error changes,
        // avoiding waking `BannedBackoff` VLANs on unrelated subnet toggles.
        if !keep_open.is_empty() {
            self.ensure_uplink_protector(session);
        }

        // Phase B: open new VLAN `utun` sessions and add newly mounted routes.
        for (vlan, desired_routes) in to_open {
            match self.open_and_attach_vlan(session, &vlan, desired_routes) {
                Ok(()) => {}
                Err(err) => {
                    vlan_errors.insert(vlan.vlan_id.clone(), format!("{err:#}"));
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        let grow_targets: Vec<(String, Vec<String>)> = {
            let st = self.state.lock().expect("vlan_host state");
            st.active_vlans
                .iter()
                .filter_map(|(id, h)| {
                    if matches!(
                        status_map.get(id).copied(),
                        Some(VlanStatusKind::BannedBackoff)
                    ) {
                        return None;
                    }
                    let desired = plan.per_vlan_routes.get(id).cloned().unwrap_or_default();
                    (h.owned_routes != desired).then(|| (id.clone(), desired))
                })
                .collect()
        };
        for (vlan_id, desired) in grow_targets {
            if let Err(err) = self.sync_active_routes(&vlan_id, desired) {
                vlan_errors.insert(vlan_id, format!("{err:#}"));
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        // Phase C: publish priority CIDRs and update live system-proxy bypass domains.
        session.set_vlan_priority_cidrs(plan.priority_cidrs.clone());
        let bypass = plan.extra_bypass_domains.clone();
        {
            let mut st = self.state.lock().expect("vlan_host state");
            st.last_plan = plan;
            st.vlan_errors = vlan_errors;
        }
        let _ = self.proxy_mgr.update_bypass_domains(&bypass);
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Consumes `VlanManager` lifecycle events and reconciles routes/subscriptions.
    pub fn spawn_event_loop(self: &Arc<Self>, session: Arc<AsyncMutex<ClientSession>>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<VlanEvent>();
        let host = Arc::clone(self);
        self.rt.spawn(async move {
            session.lock().await.vlan_manager().set_event_sender(tx);
            while let Some(event) = rx.recv().await {
                match event {
                    VlanEvent::StateChanged { status, .. } => {
                        if status == VlanStatusKind::Connected {
                            let mut guard = session.lock().await;
                            let _ = host.reconcile(&mut guard);
                        }
                        host.fire_notify();
                    }
                    VlanEvent::RequestUnmount { reason, .. } => {
                        let _ = reason;
                        let mut guard = session.lock().await;
                        let _ = host.reconcile(&mut guard);
                        drop(guard);
                        host.fire_notify();
                    }
                    VlanEvent::RefreshRequested { reason, vlan_id } => {
                        xp_client::client_log::info(format!(
                            "vlan refresh requested vlan={vlan_id} reason={reason:?}"
                        ));
                        let mut guard = session.lock().await;
                        if guard.config().subscription.is_some() {
                            let _ = guard.refresh_subscription().await;
                        }
                        let _ = host.reconcile(&mut guard);
                        drop(guard);
                        host.fire_notify();
                        let _ = matches!(reason, UnmountReason::PeerRevoked);
                    }
                }
            }
        });
    }

    pub fn current_bypass_domains(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("vlan_host state")
            .last_plan
            .extra_bypass_domains
            .clone()
    }

    pub fn active_utun_names(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("vlan_host state")
            .active_vlans
            .values()
            .map(|h| h.utun_name.clone())
            .collect()
    }

    pub fn has_active_vlans(&self) -> bool {
        !self
            .state
            .lock()
            .expect("vlan_host state")
            .active_vlans
            .is_empty()
    }

    pub fn uplink_protector_state(&self) -> Option<UplinkState> {
        self.state
            .lock()
            .expect("vlan_host state")
            .uplink_protector
            .clone()
    }

    pub fn update_uplink_state(&self, iface: String, idx: u32, gw: Option<IpAddr>) {
        let mut st = self.state.lock().expect("vlan_host state");
        if let Some(entry) = st.uplink_protector.as_mut() {
            entry.0 = iface;
            entry.1 = idx;
            entry.2 = gw;
            entry.3.set_interface_index(idx);
        }
    }

    pub fn overlay(&self) -> VlanHostOverlay {
        let st = self.state.lock().expect("vlan_host state");
        VlanHostOverlay {
            peer_public_key: st.peer_public_key.clone(),
            key_error: st.key_error.clone(),
            subnet_states: st.last_plan.subnet_states.clone(),
            vlan_errors: st.vlan_errors.clone(),
        }
    }

    /// Gracefully detaches and closes every active Virtual LAN helper `utun` session.
    pub fn shutdown_all(&self, session: &mut ClientSession) {
        let handles: Vec<ActiveVlanHandle> = {
            let mut st = self.state.lock().expect("vlan_host state");
            st.last_plan = VlanMountPlan::default();
            let drained = std::mem::take(&mut st.active_vlans);
            drained
                .into_iter()
                .map(|(id, h)| {
                    session.detach_vlan_packet_io(&id);
                    h
                })
                .collect()
        };
        session.set_vlan_priority_cidrs(Vec::new());
        for handle in handles {
            close_vlan_handle(handle);
        }
    }

    fn ensure_uplink_protector(&self, session: &ClientSession) {
        let own_utuns = self.combined_own_utuns();
        match net_route::build_typed_uplink_protector(
            self.runner.as_ref(),
            net_route::system_if_nametoindex,
        ) {
            Ok((uplink, protector)) => {
                let own_peer: IpAddr = "10.0.0.1".parse().expect("valid peer");
                if let Ok(Some((iface, gw))) =
                    net_route::detect_foreign_tun_route(self.runner.as_ref(), &own_utuns, own_peer)
                {
                    let gw_note = gw.map(|ip| format!(" -> {ip}")).unwrap_or_default();
                    let reason = format!("foreign TUN detected: {iface}{gw_note}");
                    let changed = {
                        let mut st = self.state.lock().expect("vlan_host state");
                        let diff = st.protector_fail_reason.as_deref() != Some(&reason)
                            || st.uplink_protector.is_some();
                        st.uplink_protector = None;
                        st.protector_fail_reason = Some(reason.clone());
                        diff
                    };
                    if changed {
                        session.vlan_manager().notify_network_changed(Some(Arc::new(
                            net_route::FailClosedSocketProtector::new(reason),
                        )));
                    }
                    return;
                }
                let idx = protector.interface_index();
                let (notify_prot, changed) = {
                    let mut st = self.state.lock().expect("vlan_host state");
                    let same = st.protector_fail_reason.is_none()
                        && st.uplink_protector.as_ref().is_some_and(|(i, n, g, _)| {
                            *i == uplink.interface && *n == idx && *g == uplink.gateway
                        });
                    if same {
                        (None, false)
                    } else if st.protector_fail_reason.is_none()
                        && let Some(entry) = st.uplink_protector.as_mut()
                    {
                        entry.0 = uplink.interface;
                        entry.1 = idx;
                        entry.2 = uplink.gateway;
                        entry.3.set_interface_index(idx);
                        (Some(Arc::clone(&entry.3) as Arc<dyn SocketProtector>), true)
                    } else {
                        st.protector_fail_reason = None;
                        st.uplink_protector = Some((
                            uplink.interface,
                            idx,
                            uplink.gateway,
                            Arc::clone(&protector),
                        ));
                        (Some(protector as Arc<dyn SocketProtector>), true)
                    }
                };
                if changed && let Some(prot) = notify_prot {
                    session.vlan_manager().notify_network_changed(Some(prot));
                }
            }
            Err(err) => {
                let reason = format!("physical uplink unavailable: {err}");
                let changed = {
                    let mut st = self.state.lock().expect("vlan_host state");
                    let diff = st.protector_fail_reason.as_deref() != Some(&reason)
                        || st.uplink_protector.is_some();
                    st.uplink_protector = None;
                    st.protector_fail_reason = Some(reason.clone());
                    diff
                };
                if changed {
                    session.vlan_manager().notify_network_changed(Some(Arc::new(
                        net_route::FailClosedSocketProtector::new(reason),
                    )));
                }
            }
        }
    }

    fn combined_own_utuns(&self) -> Vec<String> {
        let mut out = self.active_utun_names();
        if let Ok(detail) = TunHelperClient::status_detail(&self.helper_socket) {
            for name in detail.active_utun_names() {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    fn open_and_attach_vlan(
        &self,
        session: &mut ClientSession,
        vlan: &ProjectedVirtualLan,
        desired_routes: Vec<String>,
    ) -> Result<()> {
        let iface_cfg = VlanInterfaceConfig {
            vlan_id: vlan.vlan_id.clone(),
            mtu: vlan.payload_mtu,
            virtual_ipv4: vlan.virtual_ipv4_with_prefix()?,
            virtual_ipv6: vlan.virtual_ipv6_with_prefix()?,
        };
        let (client, utun_fd) =
            TunHelperVlanClient::open(&self.helper_socket, &iface_cfg, desired_routes.clone())?;
        let utun_name = client.utun_name().to_owned();
        let utun_io = UtunPacketIo::new(utun_fd, usize::from(vlan.payload_mtu))
            .context("wrap VLAN utun fd")?;
        if let Err(err) = session.attach_vlan_packet_io(&vlan.vlan_id, utun_io) {
            let _ = client.close();
            return Err(err);
        }
        let cancel_tx = self.spawn_eof_watcher(
            &vlan.vlan_id,
            &utun_name,
            &client,
            Arc::clone(session.vlan_manager()),
        );
        self.state
            .lock()
            .expect("vlan_host state")
            .active_vlans
            .insert(
                vlan.vlan_id.clone(),
                ActiveVlanHandle {
                    client,
                    utun_name,
                    owned_routes: desired_routes,
                    cancel_tx,
                },
            );
        Ok(())
    }

    fn sync_active_routes(&self, vlan_id: &str, desired: Vec<String>) -> Result<()> {
        let mut st = self.state.lock().expect("vlan_host state");
        let Some(handle) = st.active_vlans.get_mut(vlan_id) else {
            return Ok(());
        };
        let applied = handle.client.sync_routes(desired)?;
        handle.owned_routes = applied;
        Ok(())
    }

    fn spawn_eof_watcher(
        &self,
        vlan_id: &str,
        watched_utun: &str,
        client: &TunHelperVlanClient,
        vlan_mgr: Arc<VlanManager>,
    ) -> Option<oneshot::Sender<()>> {
        use std::os::fd::AsRawFd;
        let cloned = client.try_clone_stream().ok()?;
        // Do NOT call `set_nonblocking(true)` on `cloned`: it shares the open file description
        // with `client.stream`, which performs blocking RPCs (`sync_routes`, `close`).
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let state = Arc::clone(&self.state);
        let id = vlan_id.to_owned();
        let expected_utun = watched_utun.to_owned();
        std::thread::spawn(move || {
            let raw_fd = cloned.as_raw_fd();
            loop {
                if !matches!(
                    cancel_rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ) {
                    return;
                }
                let mut pfd = libc::pollfd {
                    fd: raw_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Safety: `pfd` references the live owned `cloned` socket for the duration of poll.
                let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if rc == 0 {
                    continue;
                }
                if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    break;
                }
                if pfd.revents & libc::POLLIN != 0 {
                    let mut byte = [0u8; 1];
                    // Safety: `MSG_PEEK | MSG_DONTWAIT` never consumes normal RPC replies or alters
                    // the socket's blocking flag; return value `0` uniquely signals peer EOF.
                    let n = unsafe {
                        libc::recv(
                            raw_fd,
                            byte.as_mut_ptr().cast(),
                            1,
                            libc::MSG_PEEK | libc::MSG_DONTWAIT,
                        )
                    };
                    if n == 0 {
                        break;
                    }
                    if n > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
            // Re-check cancellation so a graceful `close()` never triggers an error banner.
            if !matches!(
                cancel_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ) {
                return;
            }
            xp_client::client_log::warn(format!("VLAN helper stream lost for {id}"));
            let (removed, notify) = {
                let mut st = state.lock().expect("vlan_host state");
                let matches = st
                    .active_vlans
                    .get(&id)
                    .is_some_and(|h| h.utun_name == expected_utun);
                if matches {
                    let _ = st.active_vlans.remove(&id);
                    st.vlan_errors
                        .insert(id.clone(), "TUN 守护进程已断开，请重新开关专网".to_owned());
                    (true, st.notify_ui.clone())
                } else {
                    (false, None)
                }
            };
            if removed {
                vlan_mgr.detach_packet_io(&id);
                if let Some(cb) = notify {
                    cb();
                }
            }
        });
        Some(cancel_tx)
    }

    fn fire_notify(&self) {
        let cb = self
            .state
            .lock()
            .expect("vlan_host state")
            .notify_ui
            .clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

fn close_vlan_handle(handle: ActiveVlanHandle) {
    if let Some(tx) = handle.cancel_tx {
        let _ = tx.send(());
    }
    let _ = handle.client.close();
}

#[cfg(test)]
#[path = "vlan_host_tests.rs"]
mod tests;
