//! Android single-process engine shared by Activity, VpnService, and TileService (ADR 0056).

pub mod android_hooks;
pub mod engine;
pub mod jni_bridge;
pub mod vlan_host;

pub use android_hooks::AndroidPlatformHooks;
pub use engine::{
    AndroidSocketProtector, AndroidStatusPayload, HostVpnCallbacks, SingleProcessAndroidEngine,
};

#[cfg(test)]
mod tests;
