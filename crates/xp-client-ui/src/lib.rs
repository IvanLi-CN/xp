//! Shared Slint UI crate for XP desktop (macOS) and mobile (Android) clients (ADR 0056).

slint::include_modules!();

mod actions;
mod actions_prefs;
mod actions_vlan;
pub mod apply;
pub mod controller;
#[cfg(not(target_os = "android"))]
pub mod icon;
pub mod platform;

pub use apply::apply_view_to_window;
pub use controller::{UiController, UiFilterState, UiOptions};
pub use platform::{NoopPlatformHooks, PlatformHooks};

#[cfg(test)]
mod tests;
