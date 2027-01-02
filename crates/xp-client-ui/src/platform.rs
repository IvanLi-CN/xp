//! Platform host callback seam for desktop and mobile shells (ADR 0056).

use std::collections::BTreeMap;
use std::sync::Arc;
use xp_client::config::ClientIngressMode;
use xp_client::session::ClientSession;
use xp_transport::SocketProtector;

/// Host-observed kernel route mount status for one Virtual LAN CIDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VlanSubnetHostState {
    Mounted,
    SuspendedLocalOverlap,
    CrossVlanConflict,
    Unmounted,
}

/// Optional host overlay merged into the Virtual LAN Slint view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VlanHostOverlay {
    pub peer_public_key: Option<String>,
    pub key_error: Option<String>,
    pub subnet_states: BTreeMap<(String, String), VlanSubnetHostState>,
    pub vlan_errors: BTreeMap<String, String>,
}

/// Host-provided integration hooks invoked by [`crate::UiController`].
///
/// Desktop macOS wires system proxy snapshots, `Privileged TUN Helper` `utun` attachment,
/// Dock visibility, and clipboard copy. Android wires `VpnService` consent/start/stop and
/// foreground notification updates.
pub trait PlatformHooks: Send + Sync + 'static {
    /// Returns the outbound socket protector for the requested ingress mode.
    fn protector_for(&self, _mode: ClientIngressMode) -> Option<Arc<dyn SocketProtector>> {
        None
    }

    /// Optional pre-flight hook invoked *without* holding `ClientSession`'s async lock.
    ///
    /// Hosts use this for interactive prompts (e.g. macOS helper install/upgrade) so the UI
    /// refresh timer and live session state stay responsive while waiting on user input.
    fn on_prepare_ingress(&self, _mode: ClientIngressMode) -> anyhow::Result<()> {
        Ok(())
    }

    /// Optional platform override reporting an asynchronous in-flight connect transition.
    fn is_connecting(&self) -> Option<bool> {
        None
    }

    /// Optional platform override for connect/disconnect (used by Android `VpnService`).
    ///
    /// Returning `Some(result)` skips direct in-process `ClientSession::connect`/`disconnect`
    /// so the platform service owns VPN consent, foreground notification, and `tunFd`.
    fn handle_connection_toggle(&self, _currently_connected: bool) -> Option<anyhow::Result<()>> {
        None
    }

    /// Called after `ClientSession::connect` succeeds while holding the session lock.
    fn on_after_connect(
        &self,
        _session: &mut ClientSession,
        _mode: ClientIngressMode,
        _mixed_listen: Option<std::net::SocketAddr>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called before `ClientSession::disconnect` (e.g. restore system proxy or detach `utun`).
    fn on_before_disconnect(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Whether the host owns the connected tunnel lifecycle and must reload after an ingress
    /// config change (for example Android `VpnService`).
    fn reloads_connected_ingress(&self) -> bool {
        false
    }

    /// Reloads the host-managed connected tunnel after an ingress config change.
    fn on_ingress_config_changed(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called when the user requests stale-state recovery from the home banner.
    fn on_recover_host_state(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called when the user toggles Dock icon visibility on macOS.
    fn on_set_dock_hidden(&self, _hidden: bool) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called when the user toggles launch-at-login on desktop hosts.
    fn on_set_launch_at_login(&self, _enabled: bool) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called after Android per-app exclusion list changes while tunnel state is known.
    fn on_disallowed_apps_changed(&self, _currently_connected: bool) -> anyhow::Result<()> {
        Ok(())
    }

    /// Copies a short shell command (e.g. `export ALL_PROXY=...`) to the host clipboard.
    fn on_copy_text(&self, _text: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called after a window is shown from the tray to bring the app foreground.
    fn on_present_window(&self) {}

    /// Called when the user triggers Quit from the tray menu.
    fn on_quit_requested(&self) {}

    /// Optional pre-flight hook invoked without holding `ClientSession`'s lock before enabling
    /// a Virtual LAN (e.g. macOS helper install/upgrade prompt).
    fn on_prepare_vlan(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Reconciles host `utun` sessions, incremental routes, priority CIDRs, and bypass domains.
    fn on_vlan_reconcile(&self, _session: &mut ClientSession) -> anyhow::Result<()> {
        Ok(())
    }

    /// Returns host-side overlay details (Keychain public key/error, overlap badges, errors).
    fn vlan_host_overlay(&self) -> VlanHostOverlay {
        VlanHostOverlay::default()
    }
}

/// Default no-op host hooks used by headless tests and minimal runners.
#[derive(Default)]
pub struct NoopPlatformHooks;

impl PlatformHooks for NoopPlatformHooks {}
