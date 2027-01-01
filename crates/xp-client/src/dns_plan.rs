//! Parsed DNS plan derived from the Mihomo-compatible configuration (ADR 0062).

use crate::config::{DnsConfig, DnsEnhancedMode, FakeIpFilterMode};
use crate::profile::ResourceProfile;
use ipnet::IpNet;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DnsEgress {
    Direct,
    Rules,
    Proxy(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DnsServer {
    pub host: String,
    pub port: u16,
    pub tcp_only: bool,
    pub egress: DnsEgress,
}

#[derive(Debug, Clone)]
pub(crate) struct DnsPlan {
    pub enabled: bool,
    pub mode: DnsEnhancedMode,
    pub nameserver: Vec<DnsServer>,
    pub fallback: Vec<DnsServer>,
    pub fallback_geoip: bool,
    pub fallback_ipcidr: Vec<IpNet>,
    pub fallback_domain: Vec<String>,
    pub fallback_lazy_query: bool,
    pub nameserver_policy: BTreeMap<String, Vec<DnsServer>>,
    pub default_nameserver: Vec<SocketAddr>,
    pub proxy_server_nameserver: Vec<DnsServer>,
    pub proxy_server_nameserver_policy: BTreeMap<String, Vec<DnsServer>>,
    pub direct_nameserver: Vec<DnsServer>,
    pub direct_follow_policy: bool,
    pub fake_ip_range: String,
    pub fake_ip_ttl: u32,
    pub fake_ip_filter: Vec<String>,
    pub fake_ip_filter_mode: FakeIpFilterMode,
    pub fake_ip_disable_mapping: bool,
    pub geoip_table: Vec<IpNet>,
    pub legacy_route: bool,
}

impl DnsPlan {
    pub(crate) fn from_config(
        dns: &DnsConfig,
        geoip: &BTreeMap<String, Vec<String>>,
        _profile: ResourceProfile,
    ) -> Self {
        let geoip_code = dns.fallback_filter.geoip_code.trim().to_ascii_lowercase();
        let geoip_table = geoip
            .get(&geoip_code)
            .map(|cidrs| {
                cidrs
                    .iter()
                    .filter_map(|raw| raw.trim().parse::<IpNet>().ok())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            enabled: dns.enable,
            mode: dns.enhanced_mode,
            nameserver: parse_servers_with_respect(&dns.nameserver, dns.respect_rules),
            fallback: parse_servers_with_respect(&dns.fallback, dns.respect_rules),
            fallback_geoip: dns.fallback_filter.geoip,
            fallback_ipcidr: dns
                .fallback_filter
                .ipcidr
                .iter()
                .filter_map(|raw| raw.trim().parse::<IpNet>().ok())
                .collect(),
            fallback_domain: dns.fallback_filter.domain.clone(),
            fallback_lazy_query: dns.fallback_lazy_query,
            nameserver_policy: parse_policy(&dns.nameserver_policy, dns.respect_rules),
            default_nameserver: dns
                .default_nameserver
                .iter()
                .filter_map(|raw| raw.trim().parse::<SocketAddr>().ok())
                .collect(),
            proxy_server_nameserver: parse_servers(&dns.proxy_server_nameserver),
            proxy_server_nameserver_policy: parse_policy(
                &dns.proxy_server_nameserver_policy,
                false,
            ),
            direct_nameserver: parse_servers(&dns.direct_nameserver),
            direct_follow_policy: dns.direct_nameserver_follow_policy,
            fake_ip_range: dns.fake_ip_range.clone(),
            fake_ip_ttl: dns.fake_ip_ttl.max(1),
            fake_ip_filter: dns.fake_ip_filter.clone(),
            fake_ip_filter_mode: dns.fake_ip_filter_mode,
            fake_ip_disable_mapping: dns.fake_ip_disable_mapping,
            geoip_table,
            legacy_route: false,
        }
    }

    pub(crate) fn legacy(upstream: SocketAddr, _profile: ResourceProfile) -> Self {
        Self {
            enabled: true,
            mode: DnsEnhancedMode::RedirHost,
            nameserver: vec![DnsServer {
                host: upstream.ip().to_string(),
                port: upstream.port(),
                tcp_only: true,
                egress: DnsEgress::Direct,
            }],
            fallback: Vec::new(),
            fallback_geoip: false,
            fallback_ipcidr: Vec::new(),
            fallback_domain: Vec::new(),
            fallback_lazy_query: false,
            nameserver_policy: BTreeMap::new(),
            default_nameserver: Vec::new(),
            proxy_server_nameserver: Vec::new(),
            proxy_server_nameserver_policy: BTreeMap::new(),
            direct_nameserver: Vec::new(),
            direct_follow_policy: false,
            fake_ip_range: "198.18.0.1/16".into(),
            fake_ip_ttl: 1,
            fake_ip_filter: Vec::new(),
            fake_ip_filter_mode: FakeIpFilterMode::Blacklist,
            fake_ip_disable_mapping: false,
            geoip_table: Vec::new(),
            legacy_route: true,
        }
    }

    pub(crate) fn policy_for(&self, domain: &str) -> Option<&Vec<DnsServer>> {
        self.nameserver_policy
            .iter()
            .find(|(pattern, _)| domain_matches(pattern, domain))
            .map(|(_, servers)| servers)
    }

    pub(crate) fn proxy_policy_for(&self, domain: &str) -> Option<&Vec<DnsServer>> {
        self.proxy_server_nameserver_policy
            .iter()
            .find(|(pattern, _)| domain_matches(pattern, domain))
            .map(|(_, servers)| servers)
    }

    pub(crate) fn domain_fallback(&self, domain: &str) -> bool {
        self.fallback_domain
            .iter()
            .any(|pattern| domain_matches(pattern, domain))
    }

    pub(crate) fn is_polluted(&self, ip: IpAddr) -> bool {
        if self.fallback_geoip && self.geoip_table.iter().any(|net| net.contains(&ip)) {
            // belongs to the configured country
        } else if self.fallback_geoip && !is_geoip_exempt(ip) {
            return true;
        }
        self.fallback_ipcidr.iter().any(|net| net.contains(&ip))
    }

    pub(crate) fn should_use_fake(&self, domain: &str) -> bool {
        if self.mode != DnsEnhancedMode::FakeIp {
            return false;
        }
        match self.fake_ip_filter_mode {
            FakeIpFilterMode::Blacklist => !self
                .fake_ip_filter
                .iter()
                .any(|pattern| domain_matches(pattern, domain)),
            FakeIpFilterMode::Whitelist => self
                .fake_ip_filter
                .iter()
                .any(|pattern| domain_matches(pattern, domain)),
            FakeIpFilterMode::Rule => !self
                .fake_ip_filter
                .iter()
                .any(|pattern| rule_domain_matches(pattern, domain)),
        }
    }
}

fn rule_domain_matches(rule: &str, domain: &str) -> bool {
    let rule = rule.trim();
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some((kind, value)) = rule.split_once(',') {
        let value = value.trim().trim_end_matches('.').to_ascii_lowercase();
        return match kind.trim().to_ascii_uppercase().as_str() {
            "DOMAIN" => domain == value,
            "DOMAIN-SUFFIX" => domain == value || domain.ends_with(&format!(".{value}")),
            "DOMAIN-KEYWORD" => !value.is_empty() && domain.contains(&value),
            "DOMAIN-WILDCARD" => wildcard_matches(&value, &domain),
            _ => false,
        };
    }
    domain_matches(rule, &domain)
}

fn is_geoip_exempt(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || ((v6.segments()[0] & 0xfe00) == 0xfc00)
                || ((v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

pub(crate) fn domain_matches(pattern: &str, domain: &str) -> bool {
    let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if pattern.is_empty() || domain.is_empty() {
        return false;
    }
    if pattern.starts_with("rule-set:") {
        return false;
    }
    if let Some(rest) = pattern.strip_prefix("+.") {
        return domain == rest || domain.ends_with(&format!(".{rest}"));
    }
    if let Some(rest) = pattern.strip_prefix('.') {
        return domain.ends_with(&format!(".{rest}"));
    }
    if let Some(rest) = pattern.strip_prefix("*.") {
        return domain.ends_with(&format!(".{rest}"));
    }
    if pattern.contains('*') {
        return wildcard_matches(&pattern, &domain);
    }
    domain == pattern
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == value;
    }
    let mut rest = value;
    if let Some(first) = parts.first().filter(|part| !part.is_empty()) {
        let Some(stripped) = rest.strip_prefix(first) else {
            return false;
        };
        rest = stripped;
    }
    for part in &parts[1..parts.len().saturating_sub(1)] {
        if part.is_empty() {
            continue;
        }
        let Some(index) = rest.find(part) else {
            return false;
        };
        rest = &rest[index + part.len()..];
    }
    if let Some(last) = parts.last().filter(|part| !part.is_empty()) {
        return rest.ends_with(last);
    }
    true
}

fn parse_policy(
    map: &BTreeMap<String, Vec<String>>,
    respect_rules: bool,
) -> BTreeMap<String, Vec<DnsServer>> {
    map.iter()
        .map(|(key, values)| {
            (
                key.clone(),
                parse_servers_with_respect(values, respect_rules),
            )
        })
        .collect()
}

pub(crate) fn parse_servers(entries: &[String]) -> Vec<DnsServer> {
    entries.iter().filter_map(|raw| parse_server(raw)).collect()
}

fn parse_servers_with_respect(entries: &[String], respect_rules: bool) -> Vec<DnsServer> {
    entries
        .iter()
        .filter_map(|raw| {
            let mut server = parse_server(raw)?;
            if respect_rules && server.egress == DnsEgress::Direct && !raw.contains("#DIRECT") {
                server.egress = DnsEgress::Rules;
                server.tcp_only = true;
            }
            Some(server)
        })
        .collect()
}

pub(crate) fn parse_server(raw: &str) -> Option<DnsServer> {
    let trimmed = raw.trim();
    let (base, fragment) = match trimmed.split_once('#') {
        Some((base, fragment)) => (base.trim(), Some(fragment.trim())),
        None => (trimmed, None),
    };
    let (scheme, rest) = match base.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, base),
    };
    let (host, port) = split_host_port(rest)?;
    let mut tcp_only = scheme.as_deref() == Some("tcp");
    let egress = match fragment {
        None => DnsEgress::Direct,
        Some("DIRECT") => DnsEgress::Direct,
        Some("RULES") => {
            tcp_only = true;
            DnsEgress::Rules
        }
        Some(name) => {
            tcp_only = true;
            DnsEgress::Proxy(name.to_owned())
        }
    };
    Some(DnsServer {
        host,
        port,
        tcp_only,
        egress,
    })
}

fn split_host_port(address: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = address.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        (host, tail.strip_prefix(':')?)
    } else {
        address.rsplit_once(':')?
    };
    let port: u16 = port.parse().ok()?;
    if port == 0 || host.trim().is_empty() {
        return None;
    }
    Some((host.trim().to_owned(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_egress_and_policy_patterns() {
        let server = parse_server("tcp://1.1.1.1:53#Proxy").expect("server");
        assert!(server.tcp_only);
        assert_eq!(server.egress, DnsEgress::Proxy("Proxy".into()));
        let udp = parse_server("223.5.5.5:53").expect("udp");
        assert!(!udp.tcp_only);
        assert_eq!(udp.egress, DnsEgress::Direct);
        assert!(domain_matches("+.example.com", "a.example.com"));
        assert!(domain_matches("*.example.com", "a.example.com"));
        assert!(domain_matches("example.com", "example.com"));
    }
}
