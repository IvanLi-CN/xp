//! Destination policy for Hysteria2 relays.
//!
//! Hysteria2 accepts a client-chosen destination, so the data plane must not become an open
//! path to the node itself, link-local services or the cloud metadata endpoint. Public
//! destinations stay allowed; private destinations require an explicit node-local CIDR list.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use ipnet::IpNet;
use tokio::net::lookup_host;

pub(crate) const ENV_ALLOWED_PRIVATE_CIDRS: &str = "XP_HY2_ALLOWED_PRIVATE_CIDRS";
const MAX_CIDRS: usize = 64;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Node-local private-target allowlist. Policy state never enters Raft.
#[derive(Debug, Default, Clone)]
pub(crate) struct TargetPolicy {
    cidrs: Vec<IpNet>,
}

impl TargetPolicy {
    pub(crate) fn from_env() -> Self {
        Self::from_value(std::env::var(ENV_ALLOWED_PRIVATE_CIDRS).ok())
    }

    fn from_value(raw: Option<String>) -> Self {
        let Some(raw) = raw else {
            return Self::default();
        };
        let mut cidrs = Vec::new();
        for item in raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            if cidrs.len() >= MAX_CIDRS {
                break;
            }
            let Some(net) = parse_network(item) else {
                continue;
            };
            if is_private_network(net) && !cidrs.contains(&net) {
                cidrs.push(net);
            }
        }
        Self { cidrs }
    }

    /// Whether one resolved destination may be dialed.
    ///
    /// Loopback is allowed only when the listener itself is loopback-bound (tests and
    /// explicit local deployments) or for the authenticated self-test path.
    pub(crate) fn allows(&self, ip: IpAddr, allow_loopback: bool) -> bool {
        let ip = match ip {
            IpAddr::V6(value) => value
                .to_ipv4_mapped()
                .map(IpAddr::V4)
                .unwrap_or(IpAddr::V6(value)),
            other => other,
        };
        match ip {
            IpAddr::V4(ip) => {
                if ip.is_loopback() {
                    return allow_loopback;
                }
                if ip.is_link_local()
                    || ip.is_broadcast()
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || is_reserved_v4(ip)
                {
                    return false;
                }
                if ip.is_private() {
                    return self.cidrs.iter().any(|net| net.contains(&IpAddr::V4(ip)));
                }
                true
            }
            IpAddr::V6(ip) => {
                if ip.is_loopback() {
                    return allow_loopback;
                }
                if ip.is_unspecified()
                    || ip.is_multicast()
                    || ip.is_unicast_link_local()
                    || !is_global_v6(ip)
                {
                    return false;
                }
                if ip.is_unique_local() {
                    return self.cidrs.iter().any(|net| net.contains(&IpAddr::V6(ip)));
                }
                true
            }
        }
    }

    /// Resolves `host:port` (or `[v6]:port`) and keeps only permitted destinations.
    pub(crate) async fn resolve_allowed(
        &self,
        authority: &str,
        allow_loopback: bool,
    ) -> io::Result<Vec<SocketAddr>> {
        let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, lookup_host(authority))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "destination resolution timed out")
            })??;
        let allowed = resolved
            .filter(|address| self.allows(address.ip(), allow_loopback))
            .collect::<Vec<_>>();
        if allowed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "destination is not permitted by the Hysteria2 target policy",
            ));
        }
        Ok(allowed)
    }
}

fn parse_network(raw: &str) -> Option<IpNet> {
    if raw.contains('/') {
        return raw.parse().ok();
    }
    let address: IpAddr = raw.parse().ok()?;
    Some(match address {
        IpAddr::V4(address) => IpNet::V4(ipnet::Ipv4Net::new(address, 32).ok()?),
        IpAddr::V6(address) => IpNet::V6(ipnet::Ipv6Net::new(address, 128).ok()?),
    })
}

fn is_private_network(net: IpNet) -> bool {
    match net {
        IpNet::V4(net) => [
            ipnet::Ipv4Net::new(Ipv4Addr::new(10, 0, 0, 0), 8).expect("valid network"),
            ipnet::Ipv4Net::new(Ipv4Addr::new(172, 16, 0, 0), 12).expect("valid network"),
            ipnet::Ipv4Net::new(Ipv4Addr::new(192, 168, 0, 0), 16).expect("valid network"),
        ]
        .into_iter()
        .any(|parent| net.prefix_len() >= parent.prefix_len() && parent.contains(&net.network())),
        IpNet::V6(net) => {
            let parent = ipnet::Ipv6Net::new(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7)
                .expect("valid network");
            net.prefix_len() >= parent.prefix_len() && parent.contains(&net.network())
        }
    }
}

fn is_reserved_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240
        || ip.is_documentation()
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    let is_documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    let is_ietf_protocol_assignment = segments[0] == 0x2001 && segments[1] <= 0x01ff;
    (segments[0] & 0xe000) == 0x2000 && !is_documentation && !is_ietf_protocol_assignment
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(raw: &str) -> TargetPolicy {
        TargetPolicy::from_value(Some(raw.to_string()))
    }

    #[test]
    fn public_destinations_stay_allowed() {
        let policy = TargetPolicy::default();
        assert!(policy.allows("1.1.1.1".parse().unwrap(), false));
        assert!(policy.allows("2606:4700:4700::1111".parse().unwrap(), false));
    }

    #[test]
    fn loopback_and_link_local_need_the_explicit_exemption() {
        let policy = TargetPolicy::default();
        assert!(!policy.allows("127.0.0.1".parse().unwrap(), false));
        assert!(policy.allows("127.0.0.1".parse().unwrap(), true));
        assert!(!policy.allows("169.254.169.254".parse().unwrap(), true));
        assert!(!policy.allows("fe80::1".parse().unwrap(), true));
    }

    #[test]
    fn private_destinations_require_a_matching_cidr() {
        let policy = policy("192.168.50.7,10.0.0.0/8");
        assert!(policy.allows("192.168.50.7".parse().unwrap(), false));
        assert!(policy.allows("10.4.3.2".parse().unwrap(), false));
        assert!(!policy.allows("192.168.50.8".parse().unwrap(), false));
        assert!(!policy.allows("172.16.0.1".parse().unwrap(), false));
        assert!(!policy.allows("fd00::1".parse().unwrap(), false));
    }

    #[test]
    fn public_or_malformed_cidrs_are_ignored() {
        let policy = policy("0.0.0.0/0,8.8.8.0/24,not-a-cidr,10.0.0.0/8");
        // Public destinations are always allowed; a public CIDR never widens private access.
        assert!(policy.allows("8.8.8.8".parse().unwrap(), false));
        assert!(policy.allows("10.1.1.1".parse().unwrap(), false));
        assert!(!policy.allows("172.16.0.1".parse().unwrap(), false));
    }

    #[test]
    fn cgnat_and_metadata_are_never_private_exemptions() {
        let policy = policy("100.64.0.0/10");
        assert!(!policy.allows("100.64.0.1".parse().unwrap(), false));
        assert!(!policy.allows("169.254.169.254".parse().unwrap(), true));
    }
}
