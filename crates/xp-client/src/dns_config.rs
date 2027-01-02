//! Mihomo-compatible DNS, sniffer and diagnostics configuration (ADR 0062).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DnsEnhancedMode {
    #[default]
    RedirHost,
    FakeIp,
    Normal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum FakeIpFilterMode {
    #[default]
    Blacklist,
    Whitelist,
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct FallbackFilter {
    #[serde(default)]
    pub geoip: bool,
    #[serde(default = "default_geoip_code")]
    pub geoip_code: String,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub ipcidr: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub domain: Vec<String>,
}

impl Default for FallbackFilter {
    fn default() -> Self {
        Self {
            geoip: false,
            geoip_code: default_geoip_code(),
            ipcidr: Vec::new(),
            domain: Vec::new(),
        }
    }
}

fn default_geoip_code() -> String {
    "cn".into()
}

fn default_true() -> bool {
    true
}

fn default_nameserver() -> Vec<String> {
    vec!["223.5.5.5:53".into()]
}

fn default_default_nameserver() -> Vec<String> {
    vec!["223.5.5.5:53".into(), "119.29.29.29:53".into()]
}

pub(crate) fn default_fake_ip_range() -> String {
    "198.18.0.1/16".into()
}

fn default_fake_ip_ttl() -> u32 {
    1
}

fn default_cache_max_size() -> usize {
    4096
}

/// Mihomo-compatible DNS configuration (ADR 0062).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct DnsConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    #[serde(default)]
    pub enhanced_mode: DnsEnhancedMode,
    #[serde(default = "default_nameserver")]
    pub nameserver: Vec<String>,
    #[serde(default)]
    pub fallback: Vec<String>,
    #[serde(default)]
    pub fallback_filter: FallbackFilter,
    #[serde(default)]
    pub fallback_lazy_query: bool,
    #[serde(default)]
    pub nameserver_policy: BTreeMap<String, Vec<String>>,
    #[serde(default = "default_default_nameserver")]
    pub default_nameserver: Vec<String>,
    #[serde(default)]
    pub proxy_server_nameserver: Vec<String>,
    #[serde(default)]
    pub proxy_server_nameserver_policy: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub direct_nameserver: Vec<String>,
    #[serde(default)]
    pub direct_nameserver_follow_policy: bool,
    #[serde(default)]
    pub respect_rules: bool,
    #[serde(default = "default_fake_ip_range")]
    pub fake_ip_range: String,
    #[serde(default = "default_fake_ip_ttl")]
    pub fake_ip_ttl: u32,
    #[serde(default)]
    pub fake_ip_filter: Vec<String>,
    #[serde(default)]
    pub fake_ip_filter_mode: FakeIpFilterMode,
    #[serde(default)]
    pub fake_ip_disable_mapping: bool,
    #[serde(default = "default_cache_max_size")]
    pub cache_max_size: usize,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            enable: true,
            enhanced_mode: DnsEnhancedMode::RedirHost,
            nameserver: default_nameserver(),
            fallback: Vec::new(),
            fallback_filter: FallbackFilter::default(),
            fallback_lazy_query: false,
            nameserver_policy: BTreeMap::new(),
            default_nameserver: default_default_nameserver(),
            proxy_server_nameserver: Vec::new(),
            proxy_server_nameserver_policy: BTreeMap::new(),
            direct_nameserver: Vec::new(),
            direct_nameserver_follow_policy: false,
            respect_rules: false,
            fake_ip_range: default_fake_ip_range(),
            fake_ip_ttl: default_fake_ip_ttl(),
            fake_ip_filter: Vec::new(),
            fake_ip_filter_mode: FakeIpFilterMode::Blacklist,
            fake_ip_disable_mapping: false,
            cache_max_size: default_cache_max_size(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        }
    }
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = StringOrVec::deserialize(deserializer)?;
    Ok(raw.into_vec())
}

fn deserialize_opt_string_or_vec<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<StringOrVec>::deserialize(deserializer)?;
    Ok(raw.map(StringOrVec::into_vec))
}

fn deserialize_opt_nameserver_map<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<BTreeMap<String, Vec<String>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<BTreeMap<String, StringOrVec>>::deserialize(deserializer)?;
    Ok(raw.map(|map| {
        map.into_iter()
            .map(|(key, value)| (key, value.into_vec()))
            .collect()
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RawDnsConfig {
    enable: Option<bool>,
    enhanced_mode: Option<DnsEnhancedMode>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    nameserver: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    fallback: Option<Vec<String>>,
    fallback_filter: Option<FallbackFilter>,
    fallback_lazy_query: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_nameserver_map")]
    nameserver_policy: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    default_nameserver: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    proxy_server_nameserver: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_nameserver_map")]
    proxy_server_nameserver_policy: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    direct_nameserver: Option<Vec<String>>,
    direct_nameserver_follow_policy: Option<bool>,
    respect_rules: Option<bool>,
    fake_ip_range: Option<String>,
    fake_ip_ttl: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    fake_ip_filter: Option<Vec<String>>,
    fake_ip_filter_mode: Option<FakeIpFilterMode>,
    fake_ip_disable_mapping: Option<bool>,
    cache_max_size: Option<usize>,
    upstream: Option<String>,
    #[serde(rename = "bootstrap_upstream")]
    bootstrap_upstream: Option<String>,
    #[serde(rename = "cache_entries")]
    cache_entries: Option<usize>,
}

impl<'de> Deserialize<'de> for DnsConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawDnsConfig::deserialize(deserializer)?;
        let has_nameserver = raw.nameserver.is_some();
        let has_fallback = raw.fallback.is_some();
        let has_fallback_filter = raw.fallback_filter.is_some();
        let has_proxy_server_nameserver = raw.proxy_server_nameserver.is_some();
        let has_direct_nameserver = raw.direct_nameserver.is_some();
        let has_cache_max_size = raw.cache_max_size.is_some();
        let mut dns = DnsConfig::default();
        if let Some(value) = raw.enable {
            dns.enable = value;
        }
        if let Some(value) = raw.enhanced_mode {
            dns.enhanced_mode = value;
        }
        if let Some(value) = raw.nameserver {
            dns.nameserver = value;
        }
        if let Some(value) = raw.fallback {
            dns.fallback = value;
        }
        if let Some(value) = raw.fallback_filter {
            dns.fallback_filter = value;
        }
        if let Some(value) = raw.fallback_lazy_query {
            dns.fallback_lazy_query = value;
        }
        if let Some(value) = raw.nameserver_policy {
            dns.nameserver_policy = value;
        }
        if let Some(value) = raw.default_nameserver {
            dns.default_nameserver = value;
        }
        if let Some(value) = raw.proxy_server_nameserver {
            dns.proxy_server_nameserver = value;
        }
        if let Some(value) = raw.proxy_server_nameserver_policy {
            dns.proxy_server_nameserver_policy = value;
        }
        if let Some(value) = raw.direct_nameserver {
            dns.direct_nameserver = value;
        }
        if let Some(value) = raw.direct_nameserver_follow_policy {
            dns.direct_nameserver_follow_policy = value;
        }
        if let Some(value) = raw.respect_rules {
            dns.respect_rules = value;
        }
        if let Some(value) = raw.fake_ip_range {
            dns.fake_ip_range = value;
        }
        if let Some(value) = raw.fake_ip_ttl {
            dns.fake_ip_ttl = value;
        }
        if let Some(value) = raw.fake_ip_filter {
            dns.fake_ip_filter = value;
        }
        if let Some(value) = raw.fake_ip_filter_mode {
            dns.fake_ip_filter_mode = value;
        }
        if let Some(value) = raw.fake_ip_disable_mapping {
            dns.fake_ip_disable_mapping = value;
        }
        if let Some(value) = raw.cache_max_size {
            dns.cache_max_size = value;
        }
        let legacy_upstream = raw.upstream;
        let legacy_bootstrap = raw.bootstrap_upstream;
        if !has_nameserver {
            if let Some(bootstrap) = legacy_bootstrap.as_ref() {
                dns.nameserver = vec![bootstrap.clone()];
            } else if legacy_upstream.is_some() {
                dns.nameserver = default_nameserver();
            }
        }
        if !has_fallback
            && let Some(upstream) = legacy_upstream.as_ref()
            && (legacy_bootstrap.is_some() || !has_nameserver)
        {
            dns.fallback = vec![upstream.clone()];
        }
        if (legacy_upstream.is_some() || legacy_bootstrap.is_some())
            && !has_fallback_filter
            && !dns.fallback.is_empty()
        {
            dns.fallback_filter.geoip = true;
        }
        if let Some(value) = legacy_bootstrap {
            if !has_proxy_server_nameserver {
                dns.proxy_server_nameserver = vec![value.clone()];
            }
            if !has_direct_nameserver {
                dns.direct_nameserver = vec![value];
            }
        }
        if let Some(value) = raw.cache_entries
            && !has_cache_max_size
        {
            dns.cache_max_size = value;
        }
        Ok(dns)
    }
}

impl DnsConfig {
    /// Human-readable primary nameserver for status views.
    pub fn primary_upstream_display(&self) -> String {
        self.nameserver
            .first()
            .cloned()
            .unwrap_or_else(|| default_nameserver().into_iter().next().unwrap_or_default())
    }

    /// Human-readable bootstrap nameserver for status views.
    pub fn bootstrap_display(&self) -> String {
        self.proxy_server_nameserver
            .first()
            .or_else(|| self.direct_nameserver.first())
            .or_else(|| self.default_nameserver.first())
            .cloned()
            .unwrap_or_else(|| default_nameserver().into_iter().next().unwrap_or_default())
    }

    /// Returns the DNS endpoint used for direct/protected bootstrap lookups.
    pub fn effective_bootstrap_addr(&self) -> Result<SocketAddr> {
        for entry in self
            .proxy_server_nameserver
            .iter()
            .chain(self.nameserver.iter())
            .chain(self.default_nameserver.iter())
            .chain(self.direct_nameserver.iter())
        {
            if let Ok(addr) = parse_plain_socket_addr(entry) {
                return Ok(addr);
            }
        }
        anyhow::bail!("no usable DNS bootstrap address configured")
    }
}

fn parse_plain_socket_addr(raw: &str) -> Result<SocketAddr> {
    let parsed = parse_dns_server("dns", raw)?;
    let ip = parsed
        .host
        .parse::<IpAddr>()
        .with_context(|| format!("DNS upstream {raw} is not IP:port"))?;
    Ok(SocketAddr::new(ip, parsed.port))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DnsEntryMode {
    Normal,
    BootstrapDirect,
    PureIp,
}

pub(crate) struct ParsedDnsServer {
    pub host: String,
    pub port: u16,
    pub scheme: Option<String>,
    pub fragment: Option<String>,
    pub tcp_only: bool,
    pub uses_proxy: bool,
}

/// Parses the shared DNS upstream syntax used by config validation and resolver roles.
pub(crate) fn parse_dns_server(field: &str, raw: &str) -> Result<ParsedDnsServer> {
    let trimmed = raw.trim();
    anyhow::ensure!(
        !trimmed.is_empty(),
        "{field} contains an empty DNS upstream"
    );
    let (base, fragment) = match trimmed.split_once('#') {
        Some((base, fragment)) => (base.trim(), Some(fragment.trim())),
        None => (trimmed, None),
    };
    anyhow::ensure!(!base.is_empty(), "{field} {raw} has no upstream host");
    let (scheme, rest) = match base.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, base),
    };
    if let Some(scheme) = scheme.as_deref() {
        anyhow::ensure!(
            matches!(scheme, "udp" | "tcp"),
            "{field} {raw} uses unsupported DNS scheme {scheme}:// (only UDP/TCP supported)"
        );
    }
    let (host, port) =
        split_server_host_port(rest).with_context(|| format!("{field} {raw} is not host:port"))?;
    anyhow::ensure!(port != 0, "{field} {raw} has port 0");
    let host = host.trim().to_owned();
    anyhow::ensure!(!host.is_empty(), "{field} {raw} has no host");
    let mut uses_proxy = false;
    if let Some(fragment) = fragment {
        anyhow::ensure!(!fragment.is_empty(), "{field} {raw} has an empty fragment");
        match fragment {
            "DIRECT" => {}
            "RULES" => uses_proxy = true,
            _ => {
                uses_proxy = true;
                anyhow::ensure!(
                    scheme.as_deref() != Some("udp"),
                    "{field} {raw} uses udp:// with proxy fragment #{fragment}; \
                     proxy egress requires tcp://"
                );
            }
        }
    }
    let tcp_only = scheme.as_deref() == Some("tcp") || uses_proxy;
    Ok(ParsedDnsServer {
        host,
        port,
        scheme,
        fragment: fragment.map(str::to_owned),
        tcp_only,
        uses_proxy,
    })
}

fn split_server_host_port(address: &str) -> Option<(String, u16)> {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct SnifferConfig {
    #[serde(default)]
    pub enable: bool,
    #[serde(default = "default_true")]
    pub override_destination: bool,
    #[serde(default = "default_true")]
    pub force_dns_mapping: bool,
    #[serde(default = "default_true")]
    pub parse_pure_ip: bool,
    #[serde(default)]
    pub sniff: SnifferProtocols,
    #[serde(default)]
    pub skip_domain: Vec<String>,
    #[serde(default)]
    pub force_domain: Vec<String>,
    #[serde(default)]
    pub skip_src_address: Vec<String>,
    #[serde(default)]
    pub skip_dst_address: Vec<String>,
}

impl Default for SnifferConfig {
    fn default() -> Self {
        Self {
            enable: false,
            override_destination: true,
            force_dns_mapping: true,
            parse_pure_ip: true,
            sniff: SnifferProtocols::default(),
            skip_domain: Vec::new(),
            force_domain: Vec::new(),
            skip_src_address: Vec::new(),
            skip_dst_address: Vec::new(),
        }
    }
}

pub(crate) fn default_client_sniffer() -> SnifferConfig {
    SnifferConfig {
        enable: true,
        ..SnifferConfig::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SnifferProtocols {
    #[serde(rename = "TLS", alias = "tls", default)]
    pub tls: SnifferProtocol,
    #[serde(rename = "HTTP", alias = "http", default)]
    pub http: SnifferProtocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub struct SnifferProtocol {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_destination: Option<bool>,
}

impl SnifferProtocol {
    pub fn ports_or(&self, default: &[u16]) -> Vec<u16> {
        self.ports.clone().unwrap_or_else(|| default.to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiagnosticsConfig {
    #[serde(default)]
    pub flow_decisions: bool,
}

#[cfg(test)]
#[path = "dns_config_tests.rs"]
mod tests;
