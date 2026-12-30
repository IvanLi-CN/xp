//! Resolves the active physical macOS uplink interface for `IP_BOUND_IF` protection.

use crate::system_proxy::CommandRunner;
use anyhow::{Context, Result, bail};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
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

/// Parsed route table entry from `route -n get <dest>` or `route -n get -net <cidr>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntryLookup {
    pub destination: Option<String>,
    pub mask: Option<String>,
    pub interface: String,
    pub gateway: Option<IpAddr>,
}

/// Extracts `(destination, mask, interface, gateway)` from `route -n get` output.
pub fn parse_route_entry(output: &str) -> Option<RouteEntryLookup> {
    let mut destination = None;
    let mut mask = None;
    let mut interface = None;
    let mut gateway = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("destination:") {
            let dest = rest.trim();
            if !dest.is_empty() {
                destination = Some(dest.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("mask:") {
            let m = rest.trim();
            if !m.is_empty() {
                mask = Some(m.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("interface:") {
            let name = rest.trim();
            if !name.is_empty() {
                interface = Some(name.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("gateway:") {
            gateway = rest.trim().parse::<IpAddr>().ok();
        }
    }
    interface.map(|interface| RouteEntryLookup {
        destination,
        mask,
        interface,
        gateway,
    })
}

/// Extracts `(interface, gateway)` from `route -n get <dest>` output.
pub fn parse_route_lookup(output: &str) -> Option<(String, Option<IpAddr>)> {
    parse_route_entry(output).map(|entry| (entry.interface, entry.gateway))
}

/// Parses `route -n get default` output, refusing virtual `utun*` or loopback interfaces.
pub fn parse_default_route(output: &str) -> Result<PhysicalUplink> {
    let (iface, gateway) =
        parse_route_lookup(output).context("default route output has no interface")?;
    if iface.starts_with("utun") {
        bail!(
            "default route points at virtual interface '{iface}' \
             (close other TUN VPNs before enabling XP TUN mode)"
        );
    }
    if iface.starts_with("lo") {
        bail!("default route points at non-physical interface '{iface}'");
    }
    Ok(PhysicalUplink {
        interface: iface,
        gateway,
    })
}

/// Detects another active split-route `utun*` even when `default` still points at Ethernet/Wi-Fi.
///
/// Any interface listed in `own_utuns` (global proxy `utun` plus active Virtual LAN `utun`s) is
/// excluded so XP never blocks its own coexistence.
pub fn detect_foreign_tun_route(
    runner: &dyn CommandRunner,
    own_utuns: &[String],
    own_peer: IpAddr,
) -> Result<Option<(String, Option<IpAddr>)>> {
    for target in ["1.1.1.1", "128.0.0.1"] {
        let Ok(out) = runner.run("/sbin/route", &["-n", "get", target]) else {
            continue;
        };
        let Some((iface, gateway)) = parse_route_lookup(&out) else {
            continue;
        };
        let is_own = own_utuns.iter().any(|own| own == &iface);
        if iface.starts_with("utun") && !is_own && gateway != Some(own_peer) {
            return Ok(Some((iface, gateway)));
        }
    }
    Ok(None)
}

/// Converts a contiguous IPv4 subnet mask into its CIDR prefix length.
pub fn ipv4_mask_to_prefix(octets: [u8; 4]) -> Option<u8> {
    let bits = u32::from_be_bytes(octets);
    if bits == 0 {
        return None;
    }
    let ones = bits.leading_ones() as u8;
    let reconstructed = u32::MAX.checked_shl(32 - u32::from(ones)).unwrap_or(0);
    (bits == reconstructed).then_some(ones)
}

/// Converts a contiguous IPv6 subnet mask into its CIDR prefix length.
pub fn ipv6_mask_to_prefix(octets: [u8; 16]) -> Option<u8> {
    let bits = u128::from_be_bytes(octets);
    if bits == 0 {
        return None;
    }
    let ones = bits.leading_ones() as u8;
    let reconstructed = u128::MAX.checked_shl(128 - u32::from(ones)).unwrap_or(0);
    (bits == reconstructed).then_some(ones)
}

/// Enumerates directly connected subnets on active non-virtual host interfaces via `getifaddrs`.
#[cfg(unix)]
pub fn detect_physical_subnets() -> Vec<IpNet> {
    use std::ffi::CStr;
    use std::net::{Ipv4Addr, Ipv6Addr};

    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // Safety: `getifaddrs` initializes `head` on return code 0; freed by `freeifaddrs` below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return Vec::new();
    }
    let mut nets = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // Safety: `cur` is a valid node in the list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as i32;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
        if name.starts_with("utun") || name.starts_with("lo") {
            continue;
        }
        let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        if family == libc::AF_INET {
            let addr_in = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let mask_in = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(addr_in.sin_addr.s_addr));
            if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() {
                continue;
            }
            let mask = u32::from_be(mask_in.sin_addr.s_addr).to_be_bytes();
            if let Some(prefix) = ipv4_mask_to_prefix(mask)
                && let Ok(net) = Ipv4Net::new(ip, prefix)
            {
                nets.push(IpNet::V4(net.trunc()));
            }
        } else if family == libc::AF_INET6 {
            let addr_in6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            let mask_in6 = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in6) };
            let ip = Ipv6Addr::from(addr_in6.sin6_addr.s6_addr);
            if ip.is_loopback()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
            {
                continue;
            }
            if let Some(prefix) = ipv6_mask_to_prefix(mask_in6.sin6_addr.s6_addr)
                && let Ok(net) = Ipv6Net::new(ip, prefix)
            {
                nets.push(IpNet::V6(net.trunc()));
            }
        }
    }
    // Safety: `head` was returned by a successful `getifaddrs` call.
    unsafe { libc::freeifaddrs(head) };
    nets.sort();
    nets.dedup();
    nets
}

#[cfg(not(unix))]
pub fn detect_physical_subnets() -> Vec<IpNet> {
    Vec::new()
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

/// Fail-closed protector used when physical uplink detection fails in TUN mode.
#[derive(Debug, Clone)]
pub struct FailClosedSocketProtector {
    reason: String,
}

impl FailClosedSocketProtector {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl SocketProtector for FailClosedSocketProtector {
    #[cfg(unix)]
    fn protect_fd(&self, _fd: std::os::fd::RawFd, _is_ipv6: bool) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            self.reason.clone(),
        ))
    }

    #[cfg(not(unix))]
    fn protect_none(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            self.reason.clone(),
        ))
    }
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
        let err = parse_default_route(utun).unwrap_err().to_string();
        assert!(err.contains("utun4") && err.contains("TUN"), "{err}");
        let lo = "   interface: lo0\n";
        assert!(parse_default_route(lo).is_err());
    }

    #[test]
    fn fail_closed_protector_blocks_outbound_sockets() {
        let protector = FailClosedSocketProtector::new("utun4 active");
        #[cfg(unix)]
        {
            let err = protector.protect_fd(7, false).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(err.to_string().contains("utun4 active"));
        }
        #[cfg(not(unix))]
        {
            let err = protector.protect_none().unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }

    struct LookupRunner {
        low: &'static str,
        high: &'static str,
    }

    impl CommandRunner for LookupRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            match args {
                ["-n", "get", "1.1.1.1"] => Ok(self.low.to_owned()),
                ["-n", "get", "128.0.0.1"] => Ok(self.high.to_owned()),
                _ => Ok(String::new()),
            }
        }
    }

    #[test]
    fn detects_foreign_split_tun_even_when_default_route_is_physical() {
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        let clash = LookupRunner {
            low: "  gateway: 198.18.0.1\n  interface: utun9\n",
            high: "  gateway: 198.18.0.1\n  interface: utun9\n",
        };
        let own_set = vec!["utun7".to_owned(), "utun8".to_owned()];
        let found = detect_foreign_tun_route(&clash, &own_set, peer)
            .unwrap()
            .expect("must detect utun9");
        assert_eq!(found.0, "utun9");
        assert_eq!(found.1, "198.18.0.1".parse().ok());

        let own = LookupRunner {
            low: "  gateway: 10.0.0.1\n  interface: utun7\n",
            high: "  gateway: 10.0.0.1\n  interface: utun8\n",
        };
        assert!(
            detect_foreign_tun_route(&own, &own_set, peer)
                .unwrap()
                .is_none()
        );
        let vlan_only = LookupRunner {
            low: "  gateway: 100.64.10.2\n  interface: utun8\n",
            high: "  gateway: 100.64.10.2\n  interface: utun8\n",
        };
        assert!(
            detect_foreign_tun_route(&vlan_only, &own_set, peer)
                .unwrap()
                .is_none()
        );
        assert!(
            detect_foreign_tun_route(&vlan_only, &[], peer)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn converts_contiguous_ipv4_and_ipv6_netmasks() {
        assert_eq!(ipv4_mask_to_prefix([255, 255, 255, 0]), Some(24));
        assert_eq!(ipv4_mask_to_prefix([255, 255, 255, 252]), Some(30));
        assert_eq!(ipv4_mask_to_prefix([0, 0, 0, 0]), None);
        assert_eq!(ipv4_mask_to_prefix([255, 0, 255, 0]), None);
        let mut v6_64 = [0u8; 16];
        v6_64[..8].fill(0xff);
        assert_eq!(ipv6_mask_to_prefix(v6_64), Some(64));
        assert_eq!(ipv6_mask_to_prefix([0u8; 16]), None);
        let mut v6_bad = [0u8; 16];
        v6_bad[0] = 0xff;
        v6_bad[15] = 0x01;
        assert_eq!(ipv6_mask_to_prefix(v6_bad), None);
    }
}
