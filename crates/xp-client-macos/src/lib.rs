//! macOS desktop host integration helpers (system proxy, Keychain, Dock, TUN helper).

pub mod demo_fixture;
pub mod dock;
pub mod keychain;
pub mod net_route;
#[cfg(unix)]
pub mod scm_rights;
pub mod system_proxy;
#[cfg(unix)]
pub mod tun_helper;
