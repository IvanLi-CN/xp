//! Android single-process engine shared by Activity, VpnService, and TileService (ADR 0056).

pub mod engine;
#[cfg(target_os = "android")]
pub mod jni_bridge;

pub use engine::{AndroidSocketProtector, AndroidStatusPayload, SingleProcessAndroidEngine};

#[cfg(test)]
mod tests;
