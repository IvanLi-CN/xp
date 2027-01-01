//! Lenient Mihomo `dns`/`sniffer` profile import (ADR 0062).

use crate::config::{
    DnsConfig, DnsEnhancedMode, FakeIpFilterMode, FallbackFilter, SnifferConfig, SnifferProtocol,
    SnifferProtocols,
};
use serde_yaml_ng::Value;
use std::collections::{BTreeMap, BTreeSet};

type Mapping<'a> = BTreeMap<String, &'a Value>;

pub(crate) fn profile_dns(document: &Value, skipped: &mut Vec<String>) -> Option<DnsConfig> {
    let value = document.get("dns")?;
    let Some(map) = mapping(value) else {
        skipped.push("dns: not a mapping".into());
        return Some(DnsConfig::default());
    };
    let mut dns = DnsConfig::default();
    let mut seen = BTreeSet::new();
    for key in map.keys() {
        seen.insert(key.as_str());
    }
    if let Some(value) = map.get("enable").and_then(|v| v.as_bool()) {
        dns.enable = value;
    }
    if let Some(value) = map.get("enhanced-mode").and_then(|v| v.as_str()) {
        match value.trim().to_ascii_lowercase().as_str() {
            "redir-host" => dns.enhanced_mode = DnsEnhancedMode::RedirHost,
            "fake-ip" => dns.enhanced_mode = DnsEnhancedMode::FakeIp,
            "normal" => dns.enhanced_mode = DnsEnhancedMode::Normal,
            other => skipped.push(format!("dns.enhanced-mode: unsupported value {other}")),
        }
    }
    if let Some(values) = map.get("nameserver") {
        dns.nameserver = filter_servers(string_list(values), "nameserver", skipped);
    }
    if let Some(values) = map.get("fallback") {
        dns.fallback = filter_servers(string_list(values), "fallback", skipped);
    }
    if let Some(values) = map.get("nameserver-policy") {
        dns.nameserver_policy = parse_policy(values, "nameserver-policy", skipped);
    }
    if let Some(values) = map.get("default-nameserver") {
        dns.default_nameserver = string_list(values)
            .into_iter()
            .map(|raw| {
                let trimmed = raw.trim();
                if trimmed.contains(':') {
                    trimmed.to_owned()
                } else {
                    format!("{trimmed}:53")
                }
            })
            .collect();
    }
    if let Some(values) = map.get("proxy-server-nameserver") {
        dns.proxy_server_nameserver =
            filter_servers(string_list(values), "proxy-server-nameserver", skipped);
    }
    if let Some(values) = map.get("proxy-server-nameserver-policy") {
        dns.proxy_server_nameserver_policy =
            parse_policy(values, "proxy-server-nameserver-policy", skipped);
    }
    if let Some(values) = map.get("direct-nameserver") {
        dns.direct_nameserver = filter_servers(string_list(values), "direct-nameserver", skipped);
    }
    if let Some(value) = map
        .get("direct-nameserver-follow-policy")
        .and_then(|v| v.as_bool())
    {
        dns.direct_nameserver_follow_policy = value;
    }
    if let Some(value) = map.get("respect-rules").and_then(|v| v.as_bool()) {
        dns.respect_rules = value;
    }
    if let Some(value) = map.get("fallback-lazy-query").and_then(|v| v.as_bool()) {
        dns.fallback_lazy_query = value;
    }
    if let Some(value) = map.get("fake-ip-range").and_then(|v| v.as_str()) {
        dns.fake_ip_range = value.trim().to_owned();
    }
    if let Some(value) = map.get("fake-ip-ttl").and_then(|v| v.as_u64()) {
        dns.fake_ip_ttl = u32::try_from(value).unwrap_or(1);
    }
    if let Some(value) = map.get("fake-ip-disable-mapping").and_then(|v| v.as_bool()) {
        dns.fake_ip_disable_mapping = value;
    }
    if let Some(value) = map.get("cache-max-size").and_then(|v| v.as_u64()) {
        dns.cache_max_size = usize::try_from(value).unwrap_or(4096);
    }
    if let Some(value) = map.get("fake-ip-filter") {
        let entries = string_list(value);
        let mut kept = Vec::new();
        for entry in entries {
            if entry.trim().starts_with("geosite:") {
                skipped.push(format!("dns.fake-ip-filter: unsupported entry {entry}"));
            } else {
                kept.push(entry);
            }
        }
        dns.fake_ip_filter = kept;
    }
    if let Some(value) = map.get("fake-ip-filter-mode").and_then(|v| v.as_str()) {
        match value.trim().to_ascii_lowercase().as_str() {
            "blacklist" => dns.fake_ip_filter_mode = FakeIpFilterMode::Blacklist,
            "whitelist" => dns.fake_ip_filter_mode = FakeIpFilterMode::Whitelist,
            "rule" => dns.fake_ip_filter_mode = FakeIpFilterMode::Rule,
            other => skipped.push(format!(
                "dns.fake-ip-filter-mode: unsupported value {other}"
            )),
        }
    }
    if let Some(value) = map.get("fallback-filter") {
        parse_fallback_filter(value, &mut dns.fallback_filter, skipped);
    }
    const UNSUPPORTED: &[&str] = &[
        "prefer-h3",
        "listen",
        "ipv6",
        "fake-ip-range6",
        "use-hosts",
        "use-system-hosts",
        "search",
        "hosts",
        "cache-algorithm",
    ];
    for key in UNSUPPORTED {
        if seen.contains(key) {
            skipped.push(format!("dns.{key}: unsupported profile field"));
        }
    }
    for key in map.keys() {
        let known = matches!(
            key.as_str(),
            "enable"
                | "enhanced-mode"
                | "nameserver"
                | "fallback"
                | "fallback-filter"
                | "fallback-lazy-query"
                | "nameserver-policy"
                | "default-nameserver"
                | "proxy-server-nameserver"
                | "proxy-server-nameserver-policy"
                | "direct-nameserver"
                | "direct-nameserver-follow-policy"
                | "respect-rules"
                | "fake-ip-range"
                | "fake-ip-ttl"
                | "fake-ip-filter"
                | "fake-ip-filter-mode"
                | "fake-ip-disable-mapping"
                | "cache-max-size"
        ) || UNSUPPORTED.contains(&key.as_str());
        if !known {
            skipped.push(format!("dns.{key}: unsupported profile field"));
        }
    }
    Some(dns)
}

fn parse_fallback_filter(value: &Value, filter: &mut FallbackFilter, skipped: &mut Vec<String>) {
    let Some(map) = mapping(value) else {
        skipped.push("dns.fallback-filter: not a mapping".into());
        return;
    };
    for (key, value) in &map {
        match key.as_str() {
            "geoip" => {
                if let Some(flag) = value.as_bool() {
                    filter.geoip = flag;
                }
            }
            "geoip-code" => {
                if let Some(code) = value.as_str() {
                    filter.geoip_code = code.trim().to_owned();
                }
            }
            "ipcidr" => filter.ipcidr = string_list(value),
            "domain" => filter.domain = string_list(value),
            other => skipped.push(format!(
                "dns.fallback-filter.{other}: unsupported profile field"
            )),
        }
    }
}

fn parse_policy(
    value: &Value,
    label: &str,
    skipped: &mut Vec<String>,
) -> BTreeMap<String, Vec<String>> {
    let Some(map) = mapping(value) else {
        skipped.push(format!("dns.{label}: not a mapping"));
        return BTreeMap::new();
    };
    let mut policy = BTreeMap::new();
    for (key, value) in map {
        let trimmed = key.trim();
        if trimmed.starts_with("geosite:") || trimmed.starts_with("rule-set:") {
            skipped.push(format!("dns.{label}: unsupported matcher {trimmed}"));
            continue;
        }
        let servers = filter_servers(string_list(value), label, skipped);
        if !servers.is_empty() {
            policy.insert(key.clone(), servers);
        }
    }
    policy
}

fn filter_servers(entries: Vec<String>, label: &str, skipped: &mut Vec<String>) -> Vec<String> {
    let mut kept = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("https://")
            || lower.starts_with("tls://")
            || lower.starts_with("quic://")
            || lower.starts_with("dhcp://")
            || lower.starts_with("rcode://")
            || lower == "system"
            || lower.starts_with("system://")
        {
            skipped.push(format!("dns.{label}: unsupported upstream {trimmed}"));
        } else {
            kept.push(trimmed.to_owned());
        }
    }
    kept
}

fn string_list(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) => vec![text.clone()],
        Value::Sequence(sequence) => sequence
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn profile_sniffer(
    document: &Value,
    skipped: &mut Vec<String>,
) -> Option<SnifferConfig> {
    if document.get("sniffing").is_some() {
        skipped.push("sniffer: legacy sniffing is unsupported".into());
    }
    let value = document.get("sniffer")?;
    let Some(map) = mapping(value) else {
        skipped.push("sniffer: not a mapping".into());
        return Some(SnifferConfig::default());
    };
    let mut sniffer = SnifferConfig::default();
    if let Some(flag) = map.get("enable").and_then(|v| v.as_bool()) {
        sniffer.enable = flag;
    }
    if let Some(flag) = map.get("override-destination").and_then(|v| v.as_bool()) {
        sniffer.override_destination = flag;
    }
    if let Some(flag) = map.get("force-dns-mapping").and_then(|v| v.as_bool()) {
        sniffer.force_dns_mapping = flag;
    }
    if let Some(flag) = map.get("parse-pure-ip").and_then(|v| v.as_bool()) {
        sniffer.parse_pure_ip = flag;
    }
    if let Some(value) = map.get("force-domain") {
        if value.as_bool().is_some() {
            skipped.push("sniffer.force-domain: expected a list".into());
        } else {
            sniffer.force_domain = string_list(value);
        }
    }
    for (key, value) in &map {
        match key.as_str() {
            "enable"
            | "override-destination"
            | "force-dns-mapping"
            | "parse-pure-ip"
            | "force-domain" => {}
            "skip-domain" => sniffer.skip_domain = string_list(value),
            "skip-src-address" => sniffer.skip_src_address = string_list(value),
            "skip-dst-address" => sniffer.skip_dst_address = string_list(value),
            "sniff" => sniffer.sniff = parse_sniff_protocols(value, skipped),
            other => skipped.push(format!("sniffer.{other}: unsupported profile field")),
        }
    }
    Some(sniffer)
}

fn parse_sniff_protocols(value: &Value, skipped: &mut Vec<String>) -> SnifferProtocols {
    let mut protocols = SnifferProtocols::default();
    let Some(map) = mapping(value) else {
        skipped.push("sniffer.sniff: not a mapping".into());
        return protocols;
    };
    for (key, value) in map {
        match key.to_ascii_uppercase().as_str() {
            "TLS" => protocols.tls = parse_protocol(value, "sniffer.sniff.TLS", skipped),
            "HTTP" => protocols.http = parse_protocol(value, "sniffer.sniff.HTTP", skipped),
            other => skipped.push(format!("sniffer.sniff.{other}: unsupported protocol")),
        }
    }
    protocols
}

fn parse_protocol(value: &Value, label: &str, skipped: &mut Vec<String>) -> SnifferProtocol {
    let Some(map) = mapping(value) else {
        skipped.push(format!("{label}: not a mapping"));
        return SnifferProtocol::default();
    };
    let mut protocol = SnifferProtocol::default();
    if let Some(value) = map.get("ports") {
        let mut ports = Vec::new();
        for item in value.as_sequence().into_iter().flatten() {
            match item.as_u64().and_then(|port| u16::try_from(port).ok()) {
                Some(port) if port != 0 => ports.push(port),
                _ => skipped.push(format!("{label}.ports: invalid port {item:?}")),
            }
        }
        protocol.ports = Some(ports);
    }
    if let Some(flag) = map.get("override-destination").and_then(|v| v.as_bool()) {
        protocol.override_destination = Some(flag);
    }
    protocol
}

fn mapping(value: &Value) -> Option<Mapping<'_>> {
    let map = value.as_mapping()?;
    Some(
        map.iter()
            .filter_map(|(key, value)| key.as_str().map(|key| (key.to_owned(), value)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_supported_profile_dns_and_reports_skips() {
        let document: Value = serde_yaml_ng::from_str(concat!(
            "dns:\n",
            "  enable: true\n",
            "  enhanced-mode: fake-ip\n",
            "  nameserver:\n",
            "    - 1.1.1.1:53\n",
            "    - https://doh.example/dns-query\n",
            "  fallback:\n",
            "    - 8.8.8.8:53\n",
            "  fallback-filter:\n",
            "    geoip: true\n",
            "    geoip-code: jp\n",
            "    ipcidr: [240.0.0.0/4]\n",
            "    domain: [+.example.com]\n",
            "  fake-ip-filter:\n",
            "    - +.local.test\n",
            "    - geosite:cn\n",
            "  fake-ip-range6: fc00::/18\n",
            "  prefer-h3: true\n",
            "  nameserver-policy:\n",
            "    '+.corp.test': [10.0.0.53:53]\n",
        ))
        .expect("yaml");
        let mut skipped = Vec::new();
        let dns = profile_dns(&document, &mut skipped).expect("dns");
        assert_eq!(dns.enhanced_mode, DnsEnhancedMode::FakeIp);
        assert_eq!(dns.nameserver, vec!["1.1.1.1:53"]);
        assert_eq!(dns.fallback, vec!["8.8.8.8:53"]);
        assert!(dns.fallback_filter.geoip);
        assert_eq!(dns.fallback_filter.geoip_code, "jp");
        assert_eq!(dns.fallback_filter.ipcidr, vec!["240.0.0.0/4"]);
        assert_eq!(dns.fake_ip_filter, vec!["+.local.test"]);
        assert_eq!(
            dns.nameserver_policy.get("+.corp.test"),
            Some(&vec!["10.0.0.53:53".to_owned()])
        );
        assert!(skipped.iter().any(|item| item.contains("https://")));
        assert!(skipped.iter().any(|item| item.contains("geosite:")));
        assert!(skipped.iter().any(|item| item.contains("prefer-h3")));
        assert!(skipped.iter().any(|item| item.contains("fake-ip-range6")));
    }

    #[test]
    fn imports_supported_profile_sniffer() {
        let document: Value = serde_yaml_ng::from_str(concat!(
            "sniffer:\n",
            "  enable: true\n",
            "  override-destination: false\n",
            "  parse-pure-ip: false\n",
            "  sniff:\n",
            "    TLS:\n",
            "      ports: [443, 8443]\n",
            "    HTTP:\n",
            "      ports: [80]\n",
            "      override-destination: true\n",
            "  skip-domain: [+.skip.test]\n",
            "  force-domain: [+.force.test]\n",
            "  skip-src-address: [192.168.1.0/24]\n",
        ))
        .expect("yaml");
        let mut skipped = Vec::new();
        let sniffer = profile_sniffer(&document, &mut skipped).expect("sniffer");
        assert!(sniffer.enable);
        assert!(!sniffer.override_destination);
        assert!(!sniffer.parse_pure_ip);
        assert_eq!(sniffer.sniff.tls.ports, Some(vec![443, 8443]));
        assert_eq!(sniffer.sniff.http.ports, Some(vec![80]));
        assert_eq!(sniffer.sniff.http.override_destination, Some(true));
        assert_eq!(sniffer.skip_domain, vec!["+.skip.test"]);
        assert_eq!(sniffer.force_domain, vec!["+.force.test"]);
        assert!(skipped.is_empty(), "{skipped:?}");
    }
}
