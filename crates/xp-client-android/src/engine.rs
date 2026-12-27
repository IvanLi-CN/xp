//! Process-wide Android engine shared across Activity, VpnService, and TileService.

use anyhow::{Context, Result};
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
    pub revoked: bool,
    pub disallowed_apps: Vec<String>,
}

/// UI observer notified when VPN state changes; detaching never stops the active tunnel.
pub type UiObserver = Arc<dyn Fn(&SessionView) + Send + Sync>;

static GLOBAL_ENGINE: OnceLock<Arc<SingleProcessAndroidEngine>> = OnceLock::new();

/// Single-process engine shared across all Android components in the default app process.
pub struct SingleProcessAndroidEngine {
    rt: Runtime,
    session: Arc<AsyncMutex<ClientSession>>,
    active_protector: Mutex<Option<Arc<dyn SocketProtector>>>,
    ui_observer: Mutex<Option<UiObserver>>,
    revoked: Mutex<bool>,
}

impl SingleProcessAndroidEngine {
    pub fn new(config_path: PathBuf, profile: ResourceProfile) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("build android tokio runtime")?;
        let session = ClientSession::load_or_init(config_path, profile)?;
        Ok(Self {
            rt,
            session: Arc::new(AsyncMutex::new(session)),
            active_protector: Mutex::new(None),
            ui_observer: Mutex::new(None),
            revoked: Mutex::new(false),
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

    /// Starts (or replaces) the tunnel using an owned `tunFd` and `VpnService.protect`.
    pub fn start_vpn_with_fd(&self, tun_fd: OwnedFd, protect: ProtectFn) -> Result<()> {
        let protector: Arc<dyn SocketProtector> = Arc::new(AndroidSocketProtector::new(protect));
        *self.active_protector.lock().expect("protector") = Some(Arc::clone(&protector));
        *self.revoked.lock().expect("revoked") = false;
        let result = self.rt.block_on(async {
            let mut guard = self.session.lock().await;
            guard.set_ingress_mode(ClientIngressMode::Tun).await?;
            guard.connect(Some(protector)).await?;
            let packet_io = UnixFdPacketIo::new(tun_fd).context("wrap Android tunFd")?;
            guard.attach_packet_io(packet_io)?;
            Ok::<(), anyhow::Error>(())
        });
        if result.is_err() {
            self.stop_vpn();
            return result;
        }
        self.emit_snapshot();
        Ok(())
    }

    /// Stops the active VPN tunnel cleanly and clears cached socket protector.
    pub fn stop_vpn(&self) {
        self.rt.block_on(async {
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
        self.rt.block_on(async {
            let mut guard = self.session.lock().await;
            let _ = guard.notify_network_changed(protector).await;
        });
        self.emit_snapshot();
    }

    pub fn is_connected(&self) -> bool {
        self.rt
            .block_on(async { self.session.lock().await.is_connected() })
    }

    pub fn is_revoked(&self) -> bool {
        *self.revoked.lock().expect("revoked")
    }

    pub fn status_payload(&self) -> AndroidStatusPayload {
        let (connected, disallowed_apps) = self.rt.block_on(async {
            let guard = self.session.lock().await;
            let apps = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.disallowed_apps.clone())
                .unwrap_or_default();
            (guard.is_connected(), apps)
        });
        AndroidStatusPayload {
            version: xp_client::version().to_owned(),
            connected,
            revoked: *self.revoked.lock().expect("revoked"),
            disallowed_apps,
        }
    }

    pub fn status_json(&self) -> String {
        serde_json::to_string(&self.status_payload()).unwrap_or_else(|_| "{}".to_owned())
    }

    fn emit_snapshot(&self) {
        let observer = self.ui_observer.lock().expect("observer").clone();
        if let Some(cb) = observer {
            let view = self
                .rt
                .block_on(async { self.session.lock().await.snapshot_view(false) });
            cb(&view);
        }
    }
}
