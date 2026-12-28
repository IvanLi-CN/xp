//! Process-wide Android engine shared across Activity, VpnService, and TileService.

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
}

/// Callback invoking a host Android action without arguments.
pub type HostActionFn = Arc<dyn Fn() -> Result<()> + Send + Sync>;
/// Callback copying text onto the Android clipboard.
pub type HostCopyFn = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// Host callbacks registered by `MainActivity` so Slint UI drives `XpVpnService`.
pub struct HostVpnCallbacks {
    pub start_vpn: HostActionFn,
    pub stop_vpn: HostActionFn,
    pub reload_vpn: HostActionFn,
    pub copy_text: HostCopyFn,
}

/// UI observer notified when VPN state changes; detaching never stops the active tunnel.
pub type UiObserver = Arc<dyn Fn(&SessionView) + Send + Sync>;

static GLOBAL_ENGINE: OnceLock<Arc<SingleProcessAndroidEngine>> = OnceLock::new();

/// Single-process engine shared across all Android components in the default app process.
pub struct SingleProcessAndroidEngine {
    rt: Runtime,
    session: Arc<AsyncMutex<ClientSession>>,
    active_protector: Mutex<Option<Arc<dyn SocketProtector>>>,
    reserved_local_proxy: Mutex<Option<std::net::TcpListener>>,
    host_callbacks: Mutex<Option<HostVpnCallbacks>>,
    ui_observer: Mutex<Option<UiObserver>>,
    connecting: Mutex<bool>,
    revoked: Mutex<bool>,
    last_error: Mutex<Option<String>>,
}

impl SingleProcessAndroidEngine {
    pub fn new(config_path: PathBuf, profile: ResourceProfile) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("build android tokio runtime")?;
        let (session, startup_error) =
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
        Ok(Self {
            rt,
            session: Arc::new(AsyncMutex::new(session)),
            active_protector: Mutex::new(None),
            reserved_local_proxy: Mutex::new(None),
            host_callbacks: Mutex::new(None),
            ui_observer: Mutex::new(None),
            connecting: Mutex::new(false),
            revoked: Mutex::new(false),
            last_error: Mutex::new(startup_error),
        })
    }

    /// Initializes (once) and returns the process-wide shared engine singleton.
    pub fn global(config_path: PathBuf, profile: ResourceProfile) -> Result<Arc<Self>> {
        if let Some(existing) = GLOBAL_ENGINE.get() {
            return Ok(Arc::clone(existing));
        }
        let created = Arc::new(Self::new(config_path, profile)?);
        let _ = GLOBAL_ENGINE.set(Arc::clone(&created));
        Ok(Arc::clone(GLOBAL_ENGINE.get().expect("initialized")))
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

    /// Clears `MainActivity` callbacks on `Activity.onDestroy()` without stopping VPN.
    pub fn clear_host_callbacks(&self) {
        *self.host_callbacks.lock().expect("host_callbacks") = None;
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
        let cb = self
            .host_callbacks
            .lock()
            .expect("host_callbacks")
            .as_ref()
            .map(|c| Arc::clone(&c.reload_vpn));
        let Some(reload) = cb else {
            return Ok(());
        };
        *self.connecting.lock().expect("connecting") = true;
        self.emit_snapshot();
        if let Err(err) = reload() {
            *self.connecting.lock().expect("connecting") = false;
            *self.last_error.lock().expect("last_error") = Some(err.to_string());
            self.emit_snapshot();
            return Err(err);
        }
        Ok(())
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

    /// Reserves a loopback HTTP/SOCKS5 listener port for `VpnService.Builder.setHttpProxy`.
    pub fn reserve_local_proxy_port(&self) -> Result<u16> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .context("bind Android VPN loopback HTTP proxy")?;
        let port = listener
            .local_addr()
            .context("loopback proxy local_addr")?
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
            guard.attach_packet_io(packet_io)?;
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
            guard.detach_packet_io();
            guard.disconnect().await;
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
        let (connected, mtu, disallowed_apps) = self.block_on_session(async {
            let guard = self.session.lock().await;
            let apps = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.disallowed_apps.clone())
                .unwrap_or_default();
            let mtu = u32::try_from(guard.config().tun.mtu).unwrap_or(1420);
            (guard.is_connected(), mtu, apps)
        });
        AndroidStatusPayload {
            version: xp_client::version().to_owned(),
            connected,
            connecting: *self.connecting.lock().expect("connecting"),
            revoked: *self.revoked.lock().expect("revoked"),
            mtu,
            disallowed_apps,
        }
    }

    pub fn status_json(&self) -> String {
        serde_json::to_string(&self.status_payload()).unwrap_or_else(|_| "{}".to_owned())
    }

    fn emit_snapshot(&self) {
        let observer = self.ui_observer.lock().expect("observer").clone();
        let connecting = *self.connecting.lock().expect("connecting");
        if let Some(cb) = observer {
            if tokio::runtime::Handle::try_current().is_ok() {
                let session = Arc::clone(&self.session);
                self.rt.spawn(async move {
                    let view = session.lock().await.snapshot_view(connecting);
                    cb(&view);
                });
            } else {
                let view = self
                    .rt
                    .block_on(async { self.session.lock().await.snapshot_view(connecting) });
                cb(&view);
            }
        }
    }
}
