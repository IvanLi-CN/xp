//! Resolves the active physical macOS uplink interface for `IP_BOUND_IF` protection.

use crate::system_proxy::CommandRunner;
use anyhow::{Context, Result, bail};
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use xp_proxy_core::socket_protect::IfIndexSocketProtector;
use xp_transport::SocketProtector;

/// Parsed physical default route from `route -n get default`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalUplink {
    pub interface: String,
    pub gateway: Option<IpAddr>,
}

/// Parses `route -n get default` output, refusing virtual `utun*` or loopback interfaces.
pub fn parse_default_route(output: &str) -> Result<PhysicalUplink> {
    let mut interface = None;
    let mut gateway = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("interface:") {
            let name = rest.trim();
            if !name.is_empty() {
                interface = Some(name.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("gateway:") {
            gateway = rest.trim().parse::<IpAddr>().ok();
        }
    }
    let iface = interface.context("default route output has no interface")?;
    if iface.starts_with("utun") || iface.starts_with("lo") {
        bail!("default route points at non-physical interface '{iface}'");
    }
    Ok(PhysicalUplink {
        interface: iface,
        gateway,
    })
}

/// Looks up the active physical interface using `route -n get default`.
pub fn detect_physical_uplink(runner: &dyn CommandRunner) -> Result<PhysicalUplink> {
    let out = runner.run("/sbin/route", &["-n", "get", "default"])?;
    parse_default_route(&out)
}

/// Resolves an interface name to its OS interface index via `if_nametoindex`.
pub fn system_if_nametoindex(name: &str) -> Option<NonZeroU32> {
    let c_name = std::ffi::CString::new(name).ok()?;
    // Safety: `c_name` is a valid NUL-terminated string.
    let idx = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    NonZeroU32::new(idx)
}

/// Builds a typed `IfIndexSocketProtector` bound to the physical uplink interface.
pub fn build_typed_uplink_protector(
    runner: &dyn CommandRunner,
    lookup_index: impl Fn(&str) -> Option<NonZeroU32>,
) -> Result<(PhysicalUplink, Arc<IfIndexSocketProtector>)> {
    let uplink = detect_physical_uplink(runner)?;
    let idx = lookup_index(&uplink.interface)
        .with_context(|| format!("if_nametoindex failed for '{}'", uplink.interface))?;
    Ok((uplink, Arc::new(IfIndexSocketProtector::new(idx.get()))))
}

/// Builds an `IP_BOUND_IF` / `IPV6_BOUND_IF` protector bound to the physical uplink.
pub fn build_uplink_protector(
    runner: &dyn CommandRunner,
    lookup_index: impl Fn(&str) -> Option<NonZeroU32>,
) -> Result<(PhysicalUplink, Arc<dyn SocketProtector>)> {
    let (uplink, protector) = build_typed_uplink_protector(runner, lookup_index)?;
    Ok((uplink, protector))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedRouteRunner(&'static str);

    impl CommandRunner for FixedRouteRunner {
        fn run(&self, _program: &str, _args: &[&str]) -> Result<String> {
            Ok(self.0.to_owned())
        }
    }

    #[test]
    fn parses_physical_route_and_builds_protector() {
        let sample = "\
   route to: default
destination: default
       mask: default
    gateway: 192.168.1.1
  interface: en0
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING>
";
        let (uplink, _prot) =
            build_uplink_protector(&FixedRouteRunner(sample), |_| NonZeroU32::new(7)).unwrap();
        assert_eq!(uplink.interface, "en0");
        assert_eq!(uplink.gateway, "192.168.1.1".parse().ok());
    }

    #[test]
    fn rejects_utun_or_loopback_default_route() {
        let utun = "   interface: utun4\n";
        assert!(parse_default_route(utun).is_err());
        let lo = "   interface: lo0\n";
        assert!(parse_default_route(lo).is_err());
    }
}
