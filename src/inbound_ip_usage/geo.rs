use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::PersistedInboundIpGeo;

// Keep geo lookups restricted to globally routable IPs. This prevents repeatedly scheduling
// best-effort async lookups for RFC1918/CGNAT/documentation/etc addresses that can never be
// enriched by the external geo provider.
pub(super) fn is_global_geo_ip(raw: &str) -> bool {
    match raw.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => is_public_ipv4(ip),
        Ok(IpAddr::V6(ip)) => is_public_ipv6(ip),
        Err(_) => false,
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
    {
        return false;
    }

    let [a, b, c, _d] = ip.octets();

    // 0.0.0.0/8 (also includes 0.0.0.0/32)
    if a == 0 {
        return false;
    }

    // RFC 6598 carrier-grade NAT: 100.64.0.0/10
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }

    // RFC 6890 IETF Protocol Assignments: 192.0.0.0/24
    if a == 192 && b == 0 && c == 0 {
        return false;
    }

    // RFC 2544 benchmarking: 198.18.0.0/15
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }

    // Reserved for future use: 240.0.0.0/4
    if a >= 240 {
        return false;
    }

    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    // Treat IPv4-mapped/compatible addresses as IPv4 for public range checks.
    if let Some(v4) = ip.to_ipv4() {
        return is_public_ipv4(v4);
    }

    let segments = ip.segments();
    let is_documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_unique_local()
        && !ip.is_unicast_link_local()
        && !is_documentation
}

pub(super) fn format_region(geo: &PersistedInboundIpGeo) -> String {
    let mut parts = Vec::new();
    if !geo.country.is_empty() {
        parts.push(geo.country.clone());
    }
    if !geo.region.is_empty() {
        if looks_like_subdivision_code(&geo.region) && !geo.city.is_empty() {
            parts.push(format!("{} ({})", geo.city, geo.region));
        } else {
            parts.push(geo.region.clone());
        }
    } else if parts.is_empty() && !geo.city.is_empty() {
        parts.push(geo.city.clone());
    }
    parts.join(" ")
}

fn looks_like_subdivision_code(raw: &str) -> bool {
    let raw = raw.trim();
    let len = raw.len();
    if !(2..=3).contains(&len) {
        return false;
    }
    raw.chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

pub(super) fn geo_is_default(geo: &PersistedInboundIpGeo) -> bool {
    geo.country.is_empty()
        && geo.region.is_empty()
        && geo.city.is_empty()
        && geo.operator.is_empty()
}
