//! Process-wide Android engine shared across Activity, VpnService, and TileService.

use crate::vlan_host::{AndroidVlanHost, parse_physical_subnets_json};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::runtime::Runtime;
use tokio::sync::Mutex as AsyncMutex;
use xp_client::config::ClientIngressMode;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;
use xp_client::session_view::SessionView;
use xp_client::unix_packet_io::UnixFdPacketIo;
use xp_client::vlan::demux::IpNet;
use xp_client::vlan::{VlanEvent, VlanStatusKind};
use xp_transport::SocketProtector;

/// Callback invoking Android `VpnService.protect(fd)` (or a test double).
pub type ProtectFn = Arc<dyn Fn(std::os::fd::RawFd) -> io::Result<bool> + Send + Sync>;

/// Fail-closed `SocketProtector` backed by `VpnService.protect(fd)` (ADR 0057).
pub struct AndroidSocketProtector {
    protect: ProtectFn,
}

impl AndroidSocketProtector {
    pub fn new(protect: ProtectFn) -> Self {
        Self { protect }
    }
}

impl std::fmt::Debug for AndroidSocketProtector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AndroidSocketProtector").finish()
    }
}

impl SocketProtector for AndroidSocketProtector {
    #[cfg(unix)]
    fn protect_fd(&self, fd: std::os::fd::RawFd, _ipv6: bool) -> io::Result<()> {
        match (self.protect)(fd) {
            Ok(true) => Ok(()),
            Ok(false) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VpnService.protect(fd) returned false",
            )),
            Err(err) => Err(err),
        }
    }

    #[cfg(not(unix))]
    fn protect_none(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Android TUN mode requires a raw socket descriptor for VpnService.protect(fd)",
        ))
    }
}

/// Compact JSON status read by Kotlin `XpVpnService` and `XpTileService`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AndroidStatusPayload {
    pub version: String,
    pub connected: bool,
    #[serde(default)]
    pub connecting: bool,
    pub revoked: bool,
    pub mtu: u32,
    pub disallowed_apps: Vec<String>,
    #[serde(default)]
    pub vlan_ipv6_routes: Vec<String>,
}

/// Callback invoking a host Android action without arguments.
pub type HostActionFn = Arc<dyn Fn() -> Result<()> + Send + Sync>;
/// Callback copying text onto the Android clipboard.
pub type HostCopyFn = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// Host callbacks registered by `MainActivity` so Slint UI drives `XpVpnService`.
pub struct HostVpnCallbacks {
    pub token: u64,
    pub start_vpn: HostActionFn,
    pub stop_vpn: HostActionFn,
    pub reload_vpn: HostActionFn,
    pub copy_text: HostCopyFn,
}

/// UI observer notified when VPN state changes; detaching never stops the active tunnel.
pub type UiObserver = Arc<dyn Fn(&SessionView) + Send + Sync>;

static GLOBAL_ENGINE: OnceLock<Arc<SingleProcessAndroidEngine>> = OnceLock::new();
static GLOBAL_ENGINE_INIT: Mutex<()> = Mutex::new(());

/// Single-process engine shared across all Android components in the default app process.
pub struct SingleProcessAndroidEngine {
    rt: Runtime,
    session: Arc<AsyncMutex<ClientSession>>,
    active_protector: Mutex<Option<Arc<dyn SocketProtector>>>,
    reserved_local_proxy: Mutex<Option<std::net::TcpListener>>,
    vlan_host: Arc<AndroidVlanHost>,
    physical_subnets: Arc<Mutex<Vec<IpNet>>>,
    host_callbacks: Arc<Mutex<Option<HostVpnCallbacks>>>,
    ui_observer: Arc<Mutex<Option<UiObserver>>>,
    connecting: Arc<Mutex<bool>>,
    revoked: Mutex<bool>,
    last_error: Arc<Mutex<Option<String>>>,
    cached_status: Arc<Mutex<(bool, u32, Vec<String>)>>,
    vlan_event_task: tokio::task::JoinHandle<()>,
}

impl Drop for SingleProcessAndroidEngine {
    fn drop(&mut self) {
        self.vlan_event_task.abort();
    }
}

fn cache_session_status(
    cached_status: &Mutex<(bool, u32, Vec<String>)>,
    guard: &ClientSession,
    min_payload_mtu: Option<u16>,
) {
    let apps = guard
        .config()
        .ingress
        .as_ref()
        .map(|i| i.disallowed_apps.clone())
        .unwrap_or_default();
    let base_mtu = u32::try_from(guard.config().tun.mtu).unwrap_or(1420);
    let mtu = min_payload_mtu
        .map(|m| base_mtu.min(u32::from(m)))
        .unwrap_or(base_mtu);
    *cached_status.lock().expect("cached_status") = (guard.is_connected(), mtu, apps);
}

fn emit_snapshot_shared(
    rt: &tokio::runtime::Handle,
    session: &Arc<AsyncMutex<ClientSession>>,
    ui_observer: &Mutex<Option<UiObserver>>,
    connecting: &Mutex<bool>,
) {
    let observer = ui_observer.lock().expect("observer").clone();
    let is_connecting = *connecting.lock().expect("connecting");
    if let Some(cb) = observer {
        if let Ok(guard) = session.try_lock() {
            let view = guard.snapshot_view(is_connecting);
            drop(guard);
            cb(&view);
        } else {
            let session = Arc::clone(session);
            rt.spawn(async move {
                let view = session.lock().await.snapshot_view(is_connecting);
                cb(&view);
            });
        }
    }
}

fn trigger_reload_shared(
    rt: &tokio::runtime::Handle,
    session: &Arc<AsyncMutex<ClientSession>>,
    host_callbacks: &Mutex<Option<HostVpnCallbacks>>,
    ui_observer: &Mutex<Option<UiObserver>>,
    connecting: &Mutex<bool>,
    last_error: &Mutex<Option<String>>,
) -> Result<()> {
    let cb = host_callbacks
        .lock()
        .expect("host_callbacks")
        .as_ref()
        .map(|c| Arc::clone(&c.reload_vpn));
    let Some(reload) = cb else {
        return Ok(());
    };
    *connecting.lock().expect("connecting") = true;
    emit_snapshot_shared(rt, session, ui_observer, connecting);
    if let Err(err) = reload() {
        *connecting.lock().expect("connecting") = false;
        *last_error.lock().expect("last_error") = Some(err.to_string());
        emit_snapshot_shared(rt, session, ui_observer, connecting);
        return Err(err);
    }
    Ok(())
}

impl SingleProcessAndroidEngine {
    pub fn new(config_path: PathBuf, profile: ResourceProfile) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("build android tokio runtime")?;
        let (mut session, startup_error) =
            match ClientSession::load_or_init(config_path.clone(), profile) {
                Ok(session) => (session, None),
                Err(err) if config_path.exists() => {
                    let corrupt_path = config_path.with_extension("json.corrupt");
                    if std::fs::rename(&config_path, &corrupt_path).is_err() {
                        let _ = std::fs::remove_file(&config_path);
                    }
                    eprintln!("xp-client-android quarantined corrupt config: {err}");
                    let fallback = ClientSession::load_or_init(config_path, profile)?;
                    (
                        fallback,
                        Some(format!("配置文件异常，已回退默认配置：{err}")),
                    )
                }
                Err(err) => return Err(err),
            };
        if let Err(err) = session.ensure_config_vlan_peer_key() {
            eprintln!("xp-client-android failed to ensure VLAN peer key: {err:#}");
        }
        let vlan_host = Arc::new(AndroidVlanHost::new());
        vlan_host.set_peer_public_key(session.vlan_peer_public_key());
        let initial_status = {
            let apps = session
                .config()
                .ingress
                .as_ref()
                .map(|i| i.disallowed_apps.clone())
                .unwrap_or_default();
            let mtu = u32::try_from(session.config().tun.mtu).unwrap_or(1420);
            (session.is_connected(), mtu, apps)
        };
        let (vlan_event_tx, mut vlan_event_rx) = tokio::sync::mpsc::unbounded_channel();
        session.vlan_manager().set_event_sender(vlan_event_tx);

        let session = Arc::new(AsyncMutex::new(session));
        let physical_subnets = Arc::new(Mutex::new(Vec::new()));
        let host_callbacks = Arc::new(Mutex::new(None));
        let ui_observer = Arc::new(Mutex::new(None));
        let connecting = Arc::new(Mutex::new(false));
        let last_error = Arc::new(Mutex::new(startup_error));
        let cached_status = Arc::new(Mutex::new(initial_status));

        let ev_rt = rt.handle().clone();
        let ev_session = Arc::clone(&session);
        let ev_vlan_host = Arc::clone(&vlan_host);
        let ev_subnets = Arc::clone(&physical_subnets);
        let ev_callbacks = Arc::clone(&host_callbacks);
        let ev_observer = Arc::clone(&ui_observer);
        let ev_connecting = Arc::clone(&connecting);
        let ev_last_error = Arc::clone(&last_error);
        let ev_cached_status = Arc::clone(&cached_status);
        let vlan_event_task = rt.handle().spawn(async move {
            while let Some(event) = vlan_event_rx.recv().await {
                let (should_reconcile, refresh_sub) = match event {
                    VlanEvent::StateChanged { status, .. } => {
                        (status == VlanStatusKind::Connected, false)
                    }
                    VlanEvent::RequestUnmount { vlan_id, reason } => {
                        xp_client::client_log::info(format!(
                            "android vlan unmount requested vlan={vlan_id} reason={reason:?}"
                        ));
                        (true, false)
                    }
                    VlanEvent::RefreshRequested { vlan_id, reason } => {
                        xp_client::client_log::info(format!(
                            "android vlan refresh requested vlan={vlan_id} reason={reason:?}"
                        ));
                        (true, true)
                    }
                };
                let mut needs_reload = false;
                if should_reconcile {
                    let subnets = ev_subnets.lock().expect("physical_subnets").clone();
                    let mut guard = ev_session.lock().await;
                    if refresh_sub
                        && guard.config().subscription.is_some()
                        && let Err(err) = guard.refresh_subscription().await
                    {
                        xp_client::client_log::warn(format!(
                            "android vlan subscription refresh failed: {err:#}"
                        ));
                    }
                    let was_connected = guard.is_connected();
                    match ev_vlan_host.reconcile(&mut guard, &subnets) {
                        Ok(outcome) => {
                            cache_session_status(
                                &ev_cached_status,
                                &guard,
                                outcome.min_payload_mtu,
                            );
                            needs_reload = was_connected && outcome.needs_vpn_reload;
                        }
                        Err(err) => {
                            xp_client::client_log::warn(format!(
                                "android vlan reconcile failed: {err:#}"
                            ));
                        }
                    }
                }
                if needs_reload {
                    let _ = trigger_reload_shared(
                        &ev_rt,
                        &ev_session,
                        &ev_callbacks,
                        &ev_observer,
                        &ev_connecting,
                        &ev_last_error,
                    );
                }
                emit_snapshot_shared(&ev_rt, &ev_session, &ev_observer, &ev_connecting);
            }
        });

        Ok(Self {
            rt,
            session,
            active_protector: Mutex::new(None),
            reserved_local_proxy: Mutex::new(None),
            vlan_host,
            physical_subnets,
            host_callbacks,
            ui_observer,
            connecting,
            revoked: Mutex::new(false),
            last_error,
            cached_status,
            vlan_event_task,
        })
    }

    /// Initializes (once) and returns the process-wide shared engine singleton.
    pub fn global(config_path: PathBuf, profile: ResourceProfile) -> Result<Arc<Self>> {
        if let Some(existing) = GLOBAL_ENGINE.get() {
            return Ok(Arc::clone(existing));
        }
        let _init = GLOBAL_ENGINE_INIT.lock().expect("global engine init");
        if let Some(existing) = GLOBAL_ENGINE.get() {
            return Ok(Arc::clone(existing));
        }
        let created = Arc::new(Self::new(config_path, profile)?);
        let _ = GLOBAL_ENGINE.set(Arc::clone(&created));
        Ok(created)
    }

    pub fn get_global() -> Option<Arc<Self>> {
        GLOBAL_ENGINE.get().cloned()
    }

    pub fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    pub fn session(&self) -> Arc<AsyncMutex<ClientSession>> {
        Arc::clone(&self.session)
    }

    /// Attaches an Activity UI observer without restarting the running VPN service.
    pub fn attach_ui_observer(&self, observer: UiObserver) {
        *self.ui_observer.lock().expect("observer") = Some(observer);
        self.emit_snapshot();
    }

    /// Detaches the Activity UI observer on destroy/background; tunnel stays active.
    pub fn detach_ui_observer(&self) {
        *self.ui_observer.lock().expect("observer") = None;
    }

    /// Registers `MainActivity` callbacks used by [`crate::AndroidPlatformHooks`].
    pub fn set_host_callbacks(&self, callbacks: HostVpnCallbacks) {
        *self.host_callbacks.lock().expect("host_callbacks") = Some(callbacks);
    }

    /// Clears `MainActivity` callbacks unconditionally (tests and teardown fallback).
    pub fn clear_host_callbacks(&self) {
        *self.host_callbacks.lock().expect("host_callbacks") = None;
    }

    /// Clears `MainActivity` callbacks only if the stored token matches the detaching instance.
    pub fn clear_host_callbacks_if_token(&self, token: u64) {
        let mut guard = self.host_callbacks.lock().expect("host_callbacks");
        if guard.as_ref().is_some_and(|cur| cur.token == token) {
            *guard = None;
        }
    }

    /// Updates in-flight `connecting` state immediately without blocking on the session lock.
    pub fn set_connecting(&self, connecting: bool) {
        *self.connecting.lock().expect("connecting") = connecting;
        self.emit_snapshot();
    }

    /// Records VPN revocation immediately without blocking the caller on `session.lock()`.
    pub fn mark_revoked(&self) {
        *self.revoked.lock().expect("revoked") = true;
        *self.connecting.lock().expect("connecting") = false;
        self.emit_snapshot();
    }

    /// Drops an unused pre-bound loopback proxy listener when VPN establishment aborts early.
    pub fn release_reserved_local_proxy(&self) {
        *self
            .reserved_local_proxy
            .lock()
            .expect("reserved_local_proxy") = None;
    }

    pub fn request_host_start_vpn(&self) -> Result<()> {
        let cb = self
            .host_callbacks
            .lock()
            .expect("host_callbacks")
            .as_ref()
            .map(|c| Arc::clone(&c.start_vpn));
        let Some(start) = cb else {
            bail!("Android Activity 尚未就绪，无法启动 VPN");
        };
        *self.connecting.lock().expect("connecting") = true;
        *self.last_error.lock().expect("last_error") = None;
        self.emit_snapshot();
        if let Err(err) = start() {
            *self.connecting.lock().expect("connecting") = false;
            *self.last_error.lock().expect("last_error") = Some(err.to_string());
            self.emit_snapshot();
            return Err(err);
        }
        Ok(())
    }

    pub fn request_host_stop_vpn(&self) -> Result<()> {
        let cb = self
            .host_callbacks
            .lock()
            .expect("host_callbacks")
            .as_ref()
            .map(|c| Arc::clone(&c.stop_vpn));
        let Some(stop) = cb else {
            self.stop_vpn();
            return Ok(());
        };
        stop()
    }

    pub fn request_host_reload_vpn(&self) -> Result<()> {
        trigger_reload_shared(
            self.rt.handle(),
            &self.session,
            &self.host_callbacks,
            &self.ui_observer,
            &self.connecting,
            &self.last_error,
        )
    }

    pub fn request_host_copy_text(&self, text: &str) -> Result<()> {
        let cb = self
            .host_callbacks
            .lock()
            .expect("host_callbacks")
            .as_ref()
            .map(|c| Arc::clone(&c.copy_text));
        let Some(copy) = cb else {
            bail!("Android Activity 尚未就绪，无法复制");
        };
        copy(text)
    }

    pub fn on_vpn_permission_denied(&self, message: &str) {
        *self.connecting.lock().expect("connecting") = false;
        *self.last_error.lock().expect("last_error") = Some(message.to_owned());
        self.emit_snapshot();
    }

    pub fn clear_revoked(&self) {
        *self.revoked.lock().expect("revoked") = false;
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().expect("last_error").clone()
    }

    fn block_on_session<F: std::future::Future>(&self, fut: F) -> F::Output {
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| self.rt.handle().block_on(fut))
        } else {
            self.rt.block_on(fut)
        }
    }

    /// Reserves the configured HTTP/SOCKS5 listener port for `VpnService.Builder.setHttpProxy`.
    pub fn reserve_local_proxy_port(&self) -> Result<u16> {
        let bind_addr = self.block_on_session(async {
            let guard = self.session.lock().await;
            let addr = guard.mixed_bind_addr();
            if addr.ip().is_ipv6() && addr.ip().is_loopback() {
                std::net::SocketAddr::from(([127, 0, 0, 1], addr.port()))
            } else {
                addr
            }
        });
        let listener = xp_client::local_inbounds::bind_listener(bind_addr)
            .with_context(|| format!("bind Android VPN HTTP proxy {bind_addr}"))?;
        let port = listener
            .local_addr()
            .context("Android VPN proxy local_addr")?
            .port();
        *self
            .reserved_local_proxy
            .lock()
            .expect("reserved_local_proxy") = Some(listener);
        Ok(port)
    }

    /// Starts (or replaces) the tunnel using an owned `tunFd` and `VpnService.protect`.
    pub fn start_vpn_with_fd(&self, tun_fd: OwnedFd, protect: ProtectFn) -> Result<()> {
        let reserved_proxy = self
            .reserved_local_proxy
            .lock()
            .expect("reserved_local_proxy")
            .take();
        let protector: Arc<dyn SocketProtector> = Arc::new(AndroidSocketProtector::new(protect));
        *self.active_protector.lock().expect("protector") = Some(Arc::clone(&protector));
        *self.revoked.lock().expect("revoked") = false;
        *self.connecting.lock().expect("connecting") = true;
        self.emit_snapshot();
        let result = self.block_on_session(async {
            let mut guard = self.session.lock().await;
            guard.set_ingress_mode(ClientIngressMode::Tun).await?;
            guard.connect(Some(protector)).await?;
            if let Some(listener) = reserved_proxy {
                guard.attach_local_proxy(listener)?;
            }
            let packet_io = UnixFdPacketIo::new(tun_fd).context("wrap Android tunFd")?;
            let subnets = self
                .physical_subnets
                .lock()
                .expect("physical_subnets")
                .clone();
            let (proxy_io, outcome) = self.vlan_host.attach_tun(packet_io, &mut guard, &subnets)?;
            guard.attach_packet_io(proxy_io)?;
            let apps = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.disallowed_apps.clone())
                .unwrap_or_default();
            let base_mtu = u32::try_from(guard.config().tun.mtu).unwrap_or(1420);
            let mtu = outcome
                .min_payload_mtu
                .map(|m| base_mtu.min(u32::from(m)))
                .unwrap_or(base_mtu);
            *self.cached_status.lock().expect("cached_status") = (guard.is_connected(), mtu, apps);
            Ok::<(), anyhow::Error>(())
        });
        *self.connecting.lock().expect("connecting") = false;
        if let Err(err) = result {
            *self.last_error.lock().expect("last_error") = Some(err.to_string());
            self.stop_vpn();
            return Err(err);
        }
        *self.last_error.lock().expect("last_error") = None;
        self.emit_snapshot();
        Ok(())
    }

    /// Stops the active VPN tunnel cleanly and clears cached socket protector.
    pub fn stop_vpn(&self) {
        *self.connecting.lock().expect("connecting") = false;
        *self
            .reserved_local_proxy
            .lock()
            .expect("reserved_local_proxy") = None;
        self.block_on_session(async {
            let mut guard = self.session.lock().await;
            self.vlan_host.detach_tun(&mut guard);
            guard.detach_packet_io();
            guard.disconnect().await;
            let apps = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.disallowed_apps.clone())
                .unwrap_or_default();
            let mtu = u32::try_from(guard.config().tun.mtu).unwrap_or(1420);
            *self.cached_status.lock().expect("cached_status") = (false, mtu, apps);
        });
        *self.active_protector.lock().expect("protector") = None;
        self.emit_snapshot();
    }

    /// Handles `VpnService.onRevoke()` by stopping the tunnel immediately.
    pub fn on_vpn_revoked(&self) {
        *self.revoked.lock().expect("revoked") = true;
        self.stop_vpn();
    }

    /// Refreshes outbound pools and DNS cache on Wi-Fi / cellular network transitions.
    pub fn on_network_changed(&self) {
        let protector = self.active_protector.lock().expect("protector").clone();
        self.block_on_session(async {
            let mut guard = self.session.lock().await;
            let _ = guard.notify_network_changed(protector).await;
        });
        self.emit_snapshot();
    }

    /// Updates observed physical link CIDRs and reconciles local-overlap suspension.
    pub fn on_physical_subnets_changed(&self, cidrs_json: &str) {
        let parsed = parse_physical_subnets_json(cidrs_json);
        *self.physical_subnets.lock().expect("physical_subnets") = parsed.clone();
        let needs_reload = self.block_on_session(async {
            let mut guard = self.session.lock().await;
            if !guard.is_connected() {
                let _ = self.vlan_host.reconcile(&mut guard, &parsed);
                return false;
            }
            self.vlan_host
                .reconcile(&mut guard, &parsed)
                .map(|o| o.needs_vpn_reload)
                .unwrap_or(false)
        });
        if needs_reload {
            let _ = self.request_host_reload_vpn();
        }
        self.emit_snapshot();
    }

    /// Reconciles Virtual LAN state from Slint UI callbacks (already holding `session.lock()`).
    pub fn reconcile_vlan_from_ui(&self, session: &mut ClientSession) -> Result<()> {
        let subnets = self
            .physical_subnets
            .lock()
            .expect("physical_subnets")
            .clone();
        let outcome = self.vlan_host.reconcile(session, &subnets)?;
        let apps = session
            .config()
            .ingress
            .as_ref()
            .map(|i| i.disallowed_apps.clone())
            .unwrap_or_default();
        let base_mtu = u32::try_from(session.config().tun.mtu).unwrap_or(1420);
        let mtu = outcome
            .min_payload_mtu
            .map(|m| base_mtu.min(u32::from(m)))
            .unwrap_or(base_mtu);
        *self.cached_status.lock().expect("cached_status") = (session.is_connected(), mtu, apps);
        if !session.is_connected() && outcome.has_enabled_runnable {
            self.request_host_start_vpn()?;
        } else if session.is_connected() && outcome.needs_vpn_reload {
            self.request_host_reload_vpn()?;
        }
        Ok(())
    }

    pub fn vlan_host_overlay(&self) -> xp_client_ui::platform::VlanHostOverlay {
        self.vlan_host.overlay()
    }

    pub fn is_connected(&self) -> bool {
        self.block_on_session(async { self.session.lock().await.is_connected() })
    }

    pub fn is_revoked(&self) -> bool {
        *self.revoked.lock().expect("revoked")
    }

    pub fn is_connecting(&self) -> bool {
        *self.connecting.lock().expect("connecting")
    }

    pub fn status_payload(&self) -> AndroidStatusPayload {
        let (connected, mtu, disallowed_apps) = if let Ok(guard) = self.session.try_lock() {
            let apps = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.disallowed_apps.clone())
                .unwrap_or_default();
            let mtu = u32::try_from(guard.config().tun.mtu).unwrap_or(1420);
            let snapshot = (guard.is_connected(), mtu, apps);
            *self.cached_status.lock().expect("cached_status") = snapshot.clone();
            snapshot
        } else {
            self.cached_status.lock().expect("cached_status").clone()
        };
        let (vlan_ipv6_routes, min_mtu) = self.vlan_host.active_ipv6_and_mtu();
        let effective_mtu = min_mtu.map(|m| mtu.min(u32::from(m))).unwrap_or(mtu);
        AndroidStatusPayload {
            version: xp_client::version().to_owned(),
            connected,
            connecting: *self.connecting.lock().expect("connecting"),
            revoked: *self.revoked.lock().expect("revoked"),
            mtu: effective_mtu,
            disallowed_apps,
            vlan_ipv6_routes,
        }
    }

    pub fn status_json(&self) -> String {
        serde_json::to_string(&self.status_payload()).unwrap_or_else(|_| "{}".to_owned())
    }

    fn emit_snapshot(&self) {
        emit_snapshot_shared(
            self.rt.handle(),
            &self.session,
            &self.ui_observer,
            &self.connecting,
        );
    }
}
