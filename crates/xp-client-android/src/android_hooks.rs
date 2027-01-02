//! `PlatformHooks` bridging the shared Slint UI to Android `MainActivity` / `XpVpnService`.

use crate::engine::SingleProcessAndroidEngine;
use anyhow::Result;
use std::sync::Arc;
use xp_client_ui::PlatformHooks;

/// Delegates UI connection, recovery, app-exclusion reload, and copy actions to Kotlin.
pub struct AndroidPlatformHooks {
    engine: Arc<SingleProcessAndroidEngine>,
}

impl AndroidPlatformHooks {
    pub fn new(engine: Arc<SingleProcessAndroidEngine>) -> Self {
        Self { engine }
    }
}

impl PlatformHooks for AndroidPlatformHooks {
    fn is_connecting(&self) -> Option<bool> {
        Some(self.engine.is_connecting())
    }

    fn handle_connection_toggle(&self, currently_connected: bool) -> Option<Result<()>> {
        let result = if currently_connected {
            self.engine.request_host_stop_vpn()
        } else {
            self.engine.request_host_start_vpn()
        };
        Some(result)
    }

    fn on_recover_host_state(&self) -> Result<()> {
        self.engine.clear_revoked();
        self.engine.request_host_start_vpn()
    }

    fn reloads_connected_ingress(&self) -> bool {
        true
    }

    fn on_ingress_config_changed(&self) -> Result<()> {
        self.engine.request_host_reload_vpn()
    }

    fn on_disallowed_apps_changed(&self, currently_connected: bool) -> Result<()> {
        if currently_connected {
            self.engine.request_host_reload_vpn()?;
        }
        Ok(())
    }

    fn on_copy_text(&self, text: &str) -> Result<()> {
        self.engine.request_host_copy_text(text)
    }

    fn on_vlan_reconcile(&self, session: &mut xp_client::session::ClientSession) -> Result<()> {
        self.engine.reconcile_vlan_from_ui(session)
    }

    fn vlan_host_overlay(&self) -> xp_client_ui::platform::VlanHostOverlay {
        self.engine.vlan_host_overlay()
    }
}
