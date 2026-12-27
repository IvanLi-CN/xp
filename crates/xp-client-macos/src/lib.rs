//! macOS desktop host integration helpers (system proxy, Keychain, Dock, TUN helper).

pub mod demo_fixture;
pub mod dock;
pub mod helper_install;
pub mod keychain;
pub mod launch_agent;
pub mod net_route;
#[cfg(unix)]
pub mod scm_rights;
pub mod system_proxy;
#[cfg(unix)]
pub mod tun_helper;
