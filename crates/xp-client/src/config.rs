//! Client configuration document (ADR 0051).

use crate::ingress_config::validate_ingress_config;
pub use crate::ingress_config::{ClientIngressConfig, ClientIngressMode};
use crate::policy_groups::{PolicyContext, PolicyEndpoint};
use crate::profile::ResourceProfile;
use crate::routing::{CompiledRouting, RoutingConfig, RoutingMode};
pub use crate::vlan_config::{
    ProjectedExportedSubnet, ProjectedQuotaReset, ProjectedRemoteSubnet, ProjectedVirtualLan,
    ProjectionQuota, ProjectionQuotaLimit, VlanMountPrefs, VlanSnatMode,
};
use anyhow::{Context, Result};
use ipnet::{IpNet, Ipv4Net};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

#[path = "dns_config.rs"]
mod dns_config;
use dns_config::default_client_sniffer;
pub use dns_config::{
    DiagnosticsConfig, DnsConfig, DnsEnhancedMode, FakeIpFilterMode, FallbackFilter, SnifferConfig,
    SnifferProtocol, SnifferProtocols,
};

#[path = "snapshot_build.rs"]
mod snapshot_build;
pub(crate) use snapshot_build::{
    MAX_DIALER_CHAIN_DEPTH, build_pool_with_protector, build_routing_snapshot_with_health,
    resolve_address_with_upstream,
};
pub use snapshot_build::{
    build_pool, build_routing_snapshot, build_routing_snapshot_with_protector, resolve_address,
};

/// Bounds on `subscription.interval_secs`. A router should not poll a feed every minute,
/// and a month is the longest gap that still picks up a repaired feed.
pub const MIN_SUBSCRIPTION_REFRESH_SECS: u64 = 60;
pub const MAX_SUBSCRIPTION_REFRESH_SECS: u64 = 2_592_000;
/// Used when the document names no interval.
pub const DEFAULT_SUBSCRIPTION_REFRESH_SECS: u64 = 86_400;

/// One complete client configuration. Only the daemon writes this file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub wan_iface: Option<String>,
    pub tun: TunConfig,
    pub limits: LimitsConfig,
    pub dns: DnsConfig,
    /// TCP sniffing before rule matching (ADR 0062). Missing fields in older documents
    /// default to enabled so existing rule/TUN configs get the short-TTL recovery path.
    #[serde(default = "default_client_sniffer")]
    pub sniffer: SnifferConfig,
    /// Optional flow-level diagnostics.
    #[serde(default)]
    pub diagnostics: DiagnosticsConfig,
    /// Legacy single server. Kept readable so S1 documents keep working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerConfig>,
    /// Imported endpoints. Empty means the legacy `server` is the only one.
    #[serde(default)]
    pub endpoints: Vec<Endpoint>,
    /// Selected endpoint id. Empty selects the legacy `server` or the first endpoint.
    #[serde(default)]
    pub selected: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<SubscriptionConfig>,
    /// The policy the last cluster projection carried. Present only while the feed is one,
    /// because a Mihomo body has no such block and must not inherit a stale one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<ProjectionState>,
    /// Client X25519 private key for REALITY endpoints, generated on first import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reality_private_key: Option<String>,
    /// Client Ed25519 seed (43-char unpadded base64url) for OpenWrt/generic Virtual LAN auth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlan_peer_private_key: Option<String>,
    /// Optional human-readable peer label reported as `X-XP-Client-Peer-Name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlan_peer_name: Option<String>,
    /// Local Virtual LAN enablement and per-subnet route mount preferences.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vlan_mounts: BTreeMap<String, VlanMountPrefs>,
    /// Optional desktop/mobile ingress settings. Absent on OpenWrt documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress: Option<ClientIngressConfig>,
    /// Routing mode and rules. Absent in older documents, where the default is global.
    #[serde(default)]
    pub routing: RoutingConfig,
}

/// One endpoint imported from a subscription or a share URI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub server: ServerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionConfig {
    pub url: String,
    /// RFC 3339 timestamp of the last successful import.
    pub updated_at: String,
    /// Seconds between automatic refreshes; absent uses the default. A manual pull keeps
    /// whatever the operator set here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// Import `dns`/`sniffer` sections from a Mihomo profile. Local config wins when false.
    #[serde(default)]
    pub import_profile_network: bool,
}

/// What the cluster asked for, cached beside the endpoints it produced.
///
/// The operator's own selection and refresh cycle always win: these values only fill the
/// gaps, so a cluster change never silently overrides a local choice.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectionState {
    /// Content digest of the document these endpoints came from.
    #[serde(default)]
    pub generation: String,
    /// The cycle the cluster suggests, used only while the operator set none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// The endpoint the cluster prefers, used only while the operator pinned none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preferred_selected: String,
    /// Read-only cluster quota limits persisted for cold-start display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<ProjectionQuota>,
    /// Authoritative Virtual LAN memberships when fetched with `X-XP-Client-Peer-Key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_lans: Option<Vec<ProjectedVirtualLan>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunConfig {
    pub name: String,
    pub mtu: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    pub max_connections: usize,
    pub tcp_buffer_kib: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub address: String,
    pub transport: TransportConfig,
    /// Optional policy group, endpoint, or `DIRECT` used to tunnel TCP transports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialer_proxy: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportConfig {
    Reality {
        server_name: String,
        server_public_key: String,
        private_key: String,
        short_id: String,
        #[serde(default = "default_path")]
        path: String,
        uuid: String,
    },
    Ss2022 {
        server_psk: String,
        user_psk: String,
    },
    Hysteria2 {
        server_name: String,
        auth: String,
        #[serde(default)]
        cert_pin_sha256: Option<String>,
        #[serde(default)]
        obfs_password: Option<String>,
        #[serde(default)]
        allow_insecure: bool,
    },
}

fn default_path() -> String {
    "/".into()
}

impl ClientConfig {
    /// Server/transport fingerprint per endpoint id. Credentials and transitive
    /// `dialer_proxy` hop fingerprints are hashed so a changed relay invalidates
    /// dependent chained endpoints' cached health.
    pub(crate) fn endpoint_fingerprints(&self) -> BTreeMap<String, String> {
        let mut base = BTreeMap::new();
        for endpoint in &self.endpoints {
            base.insert(endpoint.id.clone(), server_fingerprint(&endpoint.server));
        }
        let mut ep_by_ref: BTreeMap<&str, &Endpoint> = BTreeMap::new();
        for ep in &self.endpoints {
            if ep.name != ep.id {
                ep_by_ref.entry(ep.name.as_str()).or_insert(ep);
            }
            ep_by_ref.insert(ep.id.as_str(), ep);
        }
        let group_map: BTreeMap<&str, &crate::policy_groups::ProxyGroup> = self
            .routing
            .proxy_groups
            .iter()
            .map(|g| (g.name.as_str(), g))
            .collect();
        let mut out = BTreeMap::new();
        for endpoint in &self.endpoints {
            let own = &base[&endpoint.id];
            if endpoint.server.dialer_proxy.is_none() {
                out.insert(endpoint.id.clone(), own.clone());
                continue;
            }
            let mut hops = std::collections::BTreeSet::new();
            collect_transitive_hop_ids(
                &endpoint.id,
                &ep_by_ref,
                &group_map,
                &mut std::collections::BTreeSet::new(),
                &mut hops,
            );
            hops.remove(endpoint.id.as_str());
            let mut hasher = Sha256::new();
            hasher.update(own.as_bytes());
            for hop_id in hops {
                hasher.update(b"|");
                hasher.update(hop_id.as_bytes());
                hasher.update(b"=");
                if let Some(fp) = base.get(hop_id) {
                    hasher.update(fp.as_bytes());
                }
            }
            out.insert(endpoint.id.clone(), hex::encode(hasher.finalize()));
        }
        if let Some(server) = &self.server {
            out.insert(String::new(), server_fingerprint(server));
        }
        out
    }

    /// Returns the endpoint the core should dial.
    pub fn active_server(&self) -> Result<&ServerConfig> {
        if !self.selected.is_empty() {
            return self
                .endpoints
                .iter()
                .find(|endpoint| endpoint.id == self.selected)
                .map(|endpoint| &endpoint.server)
                .with_context(|| format!("selected endpoint {} is missing", self.selected));
        }
        // A cluster preference fills the gap only while the operator pinned nothing.
        let preferred = self
            .projection
            .as_ref()
            .map(|projection| projection.preferred_selected.as_str())
            .filter(|id| !id.is_empty())
            .and_then(|id| self.endpoints.iter().find(|endpoint| endpoint.id == id));
        if let Some(endpoint) = preferred {
            return Ok(&endpoint.server);
        }
        if let Some(endpoint) = self.endpoints.first() {
            return Ok(&endpoint.server);
        }
        self.server
            .as_ref()
            .context("no server configured: set server or import endpoints")
    }

    /// The refresh cycle in force: the operator's value, else the cluster's, else the default.
    pub fn effective_interval_secs(&self) -> Option<u64> {
        self.subscription
            .as_ref()
            .and_then(|feed| feed.interval_secs)
            .or_else(|| {
                self.projection
                    .as_ref()
                    .and_then(|projection| projection.interval_secs)
            })
    }

    /// The endpoint the core dials: the operator pin, else a resolvable cluster preference,
    /// else the first entry. Empty only when the set is empty.
    pub fn effective_selected_id(&self) -> String {
        if !self.selected.is_empty() {
            return self.selected.clone();
        }
        self.prefers_projection(&self.endpoints)
            .then(|| {
                self.projection
                    .as_ref()
                    .map(|projection| projection.preferred_selected.clone())
            })
            .flatten()
            .or_else(|| self.endpoints.first().map(|endpoint| endpoint.id.clone()))
            .unwrap_or_default()
    }

    /// True while an unpinned selection resolves through the cluster preference in `endpoints`.
    pub fn prefers_projection(&self, endpoints: &[Endpoint]) -> bool {
        self.projection
            .as_ref()
            .map(|projection| projection.preferred_selected.as_str())
            .is_some_and(|id| !id.is_empty() && endpoints.iter().any(|endpoint| endpoint.id == id))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::from_text(&text, path)
    }

    /// Reads a document for a read-only surface such as `/api/status`. Writers still go
    /// through [`load`](Self::load) and [`validate_with`](Self::validate_with); this path
    /// avoids compiling the routing table on every status poll.
    pub fn load_unvalidated(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
    }

    /// Reads the snapshot the daemon passes over an inherited fd, so the core never needs
    /// read access to a file that carries credentials (ADR 0052).
    pub fn load_fd(fd: i32, origin: &Path) -> Result<Self> {
        use std::io::Read;
        use std::os::fd::FromRawFd;
        // SAFETY: the daemon owns this read-only fd, clears `CLOEXEC` on it, and passes it to
        // exactly this process; taking ownership here is what closes it afterwards.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut text = String::new();
        file.read_to_string(&mut text)
            .with_context(|| format!("read inherited config for {}", origin.display()))?;
        Self::from_text(&text, origin)
    }

    fn from_text(text: &str, origin: &Path) -> Result<Self> {
        let config: Self =
            serde_json::from_str(text).with_context(|| format!("parse {}", origin.display()))?;
        config.validate()?;
        Ok(config)
    }

    /// Rejects a document the core cannot start with.
    ///
    /// Every writer goes through here, so a value that would fail at `Prepare` never
    /// reaches disk and never turns into an unexplained import failure.
    pub fn validate(&self) -> Result<()> {
        self.validate_with(ResourceProfile::Soft)
    }

    /// Same checks as [`validate`], plus the ceilings of the active resource profile.
    /// A value above the ceiling is rejected instead of being silently clamped, so an
    /// operator who wants it chooses the matching profile.
    pub fn validate_with(&self, profile: ResourceProfile) -> Result<()> {
        anyhow::ensure!(
            self.schema_version == 1,
            "unsupported schema_version {} (expected 1)",
            self.schema_version
        );
        let local_rule_count = self
            .routing
            .rules
            .iter()
            .filter(|line| {
                let line = line.trim();
                !line.is_empty() && !line.starts_with('#')
            })
            .count();
        anyhow::ensure!(
            local_rule_count <= profile.max_rules(),
            "routing.rules has {local_rule_count} rules, exceeding the {} profile ceiling \
             of {} rules; lower it or use a profile with a higher ceiling",
            profile.name(),
            profile.max_rules()
        );
        let compiled = self.compile_routing_with(profile.max_rules())?;
        validate_iface("tun.name", &self.tun.name)?;
        anyhow::ensure!(
            (576..=9000).contains(&self.tun.mtu),
            "tun.mtu {} is outside 576..9000",
            self.tun.mtu
        );
        anyhow::ensure!(
            (1..=10_000).contains(&self.limits.max_connections),
            "limits.max_connections {} is outside 1..10000",
            self.limits.max_connections
        );
        anyhow::ensure!(
            (4..=1024).contains(&self.limits.tcp_buffer_kib),
            "limits.tcp_buffer_kib {} is outside 4..1024",
            self.limits.tcp_buffer_kib
        );
        anyhow::ensure!(
            (16..=65_536).contains(&self.dns.cache_max_size),
            "dns.cache-max-size {} is outside 16..65536",
            self.dns.cache_max_size
        );
        anyhow::ensure!(
            self.limits.max_connections <= profile.max_connections(),
            "limits.max_connections {} exceeds the {} profile ceiling of {}; \
             lower it or use a profile with a higher ceiling",
            self.limits.max_connections,
            profile.name(),
            profile.max_connections()
        );
        anyhow::ensure!(
            self.limits.tcp_buffer_kib <= profile.max_tcp_buffer_kib(),
            "limits.tcp_buffer_kib {} exceeds the {} profile ceiling of {}; \
             lower it or use a profile with a higher ceiling",
            self.limits.tcp_buffer_kib,
            profile.name(),
            profile.max_tcp_buffer_kib()
        );
        anyhow::ensure!(
            self.dns.cache_max_size <= profile.max_dns_cache_entries(),
            "dns.cache-max-size {} exceeds the {} profile ceiling of {}; \
             lower it or use a profile with a higher ceiling",
            self.dns.cache_max_size,
            profile.name(),
            profile.max_dns_cache_entries()
        );
        self.validate_dns()?;
        self.validate_sniffer()?;
        if let Some(iface) = &self.wan_iface {
            validate_iface("wan_iface", iface)?;
        }
        if let Some(ingress) = &self.ingress {
            validate_ingress_config(ingress)?;
        }
        crate::vlan_config::validate_vlan_config(self)?;
        if let Some(server) = &self.server {
            validate_server("server", server)?;
            anyhow::ensure!(
                server.dialer_proxy.is_none(),
                "server: legacy single server cannot set dialer_proxy"
            );
        }
        for endpoint in &self.endpoints {
            validate_server(&endpoint.name, &endpoint.server)?;
        }
        snapshot_build::validate_dialer_proxy_graph(&self.endpoints, &compiled.groups)?;
        if let Some(subscription) = &self.subscription {
            // A feed that cannot be fetched or scheduled would be persisted and then fail
            // on every tick, so both the scheme and the interval are checked here.
            let url = url::Url::parse(&subscription.url)
                .with_context(|| format!("subscription.url {} is not a url", subscription.url))?;
            anyhow::ensure!(
                matches!(url.scheme(), "http" | "https"),
                "subscription.url {} is not http or https",
                subscription.url
            );
            if let Some(interval) = subscription.interval_secs {
                anyhow::ensure!(
                    (MIN_SUBSCRIPTION_REFRESH_SECS..=MAX_SUBSCRIPTION_REFRESH_SECS)
                        .contains(&interval),
                    "subscription.interval_secs {interval} is outside \
                     {MIN_SUBSCRIPTION_REFRESH_SECS}..{MAX_SUBSCRIPTION_REFRESH_SECS}"
                );
            }
        }
        // The same bounds apply to a cluster suggestion: it becomes the cycle in force
        // whenever the operator has not set one.
        if let Some(interval) = self
            .projection
            .as_ref()
            .and_then(|projection| projection.interval_secs)
        {
            anyhow::ensure!(
                (MIN_SUBSCRIPTION_REFRESH_SECS..=MAX_SUBSCRIPTION_REFRESH_SECS).contains(&interval),
                "projection interval_secs {interval} is out of range"
            );
        }
        if !self.selected.is_empty() || self.server.is_some() || !self.endpoints.is_empty() {
            // A selection that no longer resolves leaves the core with nothing to dial.
            self.active_server()?;
        }
        Ok(())
    }

    /// Whether the core has enough configuration to run. A direct (or direct-only rule)
    /// document does not need an endpoint; a document that needs `PROXY` does.
    pub fn core_can_run(&self) -> bool {
        self.core_can_run_with(ResourceProfile::Soft)
    }

    /// Profile-aware form: the compiled rule set is the one the core will activate.
    pub fn core_can_run_with(&self, profile: ResourceProfile) -> bool {
        if self.has_runnable_virtual_lan() {
            return true;
        }
        let Ok(compiled) = self.compile_routing_with(profile.max_rules()) else {
            return false;
        };
        if self.projection.is_some()
            && self.endpoints.is_empty()
            && self.server.is_none()
            && self.routing.mode != RoutingMode::Direct
        {
            return false;
        }
        !compiled.requires_proxy(self.routing.mode) || self.active_server().is_ok()
    }

    /// Compiles the routing document with the endpoints and selected exit that give group
    /// members and rule targets their names.
    pub fn compile_routing_with(&self, limit: usize) -> Result<CompiledRouting> {
        let endpoints: Vec<PolicyEndpoint> = self
            .endpoints
            .iter()
            .map(|endpoint| PolicyEndpoint {
                id: endpoint.id.clone(),
                name: endpoint.name.clone(),
            })
            .collect();
        let selected = self.effective_selected_id();
        let selected_ref = if selected.is_empty() {
            None
        } else {
            Some(selected.as_str())
        };
        self.routing.compile_with_context(
            limit,
            PolicyContext {
                endpoints: &endpoints,
                selected_endpoint: selected_ref,
                legacy_server: self.endpoints.is_empty() && self.server.is_some(),
            },
        )
    }
}

fn server_fingerprint(server: &ServerConfig) -> String {
    let bytes = serde_json::to_vec(server).expect("serialize endpoint config");
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn collect_transitive_hop_ids<'a>(
    ep_id: &'a str,
    ep_by_ref: &BTreeMap<&'a str, &'a Endpoint>,
    groups: &BTreeMap<&'a str, &'a crate::policy_groups::ProxyGroup>,
    visiting: &mut std::collections::BTreeSet<&'a str>,
    out: &mut std::collections::BTreeSet<&'a str>,
) {
    if !visiting.insert(ep_id) {
        return;
    }
    if let Some(ep) = ep_by_ref.get(ep_id).copied()
        && let Some(raw_dp) = ep.server.dialer_proxy.as_deref()
    {
        let mut seen_groups = std::collections::BTreeSet::new();
        let mut direct_hops = std::collections::BTreeSet::new();
        collect_config_target_hops(
            raw_dp.trim(),
            ep_by_ref,
            groups,
            &mut seen_groups,
            &mut direct_hops,
        );
        for hop in direct_hops {
            if out.insert(hop) {
                collect_transitive_hop_ids(hop, ep_by_ref, groups, visiting, out);
            }
        }
    }
    visiting.remove(ep_id);
}

fn collect_config_target_hops<'a>(
    target: &'a str,
    ep_by_ref: &BTreeMap<&'a str, &'a Endpoint>,
    groups: &BTreeMap<&'a str, &'a crate::policy_groups::ProxyGroup>,
    seen_groups: &mut std::collections::BTreeSet<&'a str>,
    out: &mut std::collections::BTreeSet<&'a str>,
) {
    let target = target.trim();
    if let Some(ep) = ep_by_ref.get(target).copied() {
        out.insert(ep.id.as_str());
        return;
    }
    if !seen_groups.insert(target) {
        return;
    }
    if let Some(group) = groups.get(target).copied() {
        for member in &group.proxies {
            collect_config_target_hops(member.as_str(), ep_by_ref, groups, seen_groups, out);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DnsEntryMode {
    Normal,
    BootstrapDirect,
    PureIp,
}

struct ParsedDnsEntry {
    uses_proxy: bool,
}

fn parse_dns_entry(field: &str, raw: &str, mode: DnsEntryMode) -> Result<ParsedDnsEntry> {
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
        split_host_port(rest).with_context(|| format!("{field} {raw} is not host:port"))?;
    anyhow::ensure!(port != 0, "{field} {raw} has port 0");
    let host = host.trim().to_owned();
    anyhow::ensure!(!host.is_empty(), "{field} {raw} has no host");
    let ip = host.parse::<IpAddr>().ok();
    if let Some(ip) = ip {
        anyhow::ensure!(!ip.is_loopback(), "{field} {raw} is loopback");
    } else {
        let lower = host.to_ascii_lowercase();
        anyhow::ensure!(
            lower != "localhost" && !lower.ends_with(".localhost"),
            "{field} {raw} is loopback"
        );
    }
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
    match mode {
        DnsEntryMode::Normal => {}
        DnsEntryMode::BootstrapDirect => {
            anyhow::ensure!(
                !uses_proxy,
                "{field} {raw} must be a direct bootstrap entry (reject #RULES and proxy fragments)"
            );
        }
        DnsEntryMode::PureIp => {
            anyhow::ensure!(scheme.is_none(), "{field} {raw} must be a bare IP:port");
            anyhow::ensure!(
                fragment.is_none(),
                "{field} {raw} must not carry a fragment"
            );
            anyhow::ensure!(ip.is_some(), "{field} {raw} must be a pure IP:port");
        }
    }
    Ok(ParsedDnsEntry { uses_proxy })
}

pub(crate) fn validate_dns_entry(field: &str, raw: &str, mode: DnsEntryMode) -> Result<()> {
    parse_dns_entry(field, raw, mode).map(|_| ())
}

pub(crate) fn validate_domain_matcher(field: &str, raw: &str) -> Result<()> {
    let value = raw.trim();
    anyhow::ensure!(!value.is_empty(), "{field} contains an empty matcher");
    anyhow::ensure!(
        !value.starts_with("geosite:"),
        "{field} does not support geosite: ({value})"
    );
    anyhow::ensure!(
        !value.starts_with("rule-set:"),
        "{field} does not support rule-set: ({value})"
    );
    anyhow::ensure!(
        !value.chars().any(char::is_whitespace),
        "{field} {value} contains whitespace"
    );
    Ok(())
}

fn parse_cidr(field: &str, raw: &str) -> Result<IpNet> {
    raw.trim()
        .parse::<IpNet>()
        .with_context(|| format!("{field} {raw} is not a CIDR"))
}

fn parse_ipv4_cidr(field: &str, raw: &str) -> Result<Ipv4Net> {
    let trimmed = raw.trim();
    let (addr, prefix) = trimmed
        .split_once('/')
        .with_context(|| format!("{field} {raw} is not a CIDR"))?;
    let ip: Ipv4Addr = addr
        .parse()
        .with_context(|| format!("{field} {raw} is not an IPv4 address"))?;
    let prefix: u8 = prefix
        .parse()
        .with_context(|| format!("{field} {raw} has an invalid prefix"))?;
    let net = Ipv4Net::new(ip, prefix)
        .map_err(|_| anyhow::anyhow!("{field} {raw} has an invalid prefix"))?;
    Ok(net.trunc())
}

pub(crate) fn validate_fake_ip_range(raw: &str) -> Result<()> {
    let fake_net = parse_ipv4_cidr("dns.fake-ip-range", raw)?;
    for blocked in [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "127.0.0.0/8",
        "169.254.0.0/16",
    ] {
        let blocked = parse_ipv4_cidr("reserved range", blocked)?;
        anyhow::ensure!(
            !ipv4_overlaps(fake_net, blocked),
            "dns.fake-ip-range {raw} overlaps reserved range {blocked}"
        );
    }
    Ok(())
}

fn ipv4_overlaps(left: Ipv4Net, right: Ipv4Net) -> bool {
    let left_start = u32::from(left.network());
    let left_end = u32::from(left.broadcast());
    let right_start = u32::from(right.network());
    let right_end = u32::from(right.broadcast());
    left_start <= right_end && right_start <= left_end
}

impl ClientConfig {
    fn validate_dns(&self) -> Result<()> {
        let dns = &self.dns;
        if dns.enable {
            anyhow::ensure!(
                !dns.nameserver.is_empty(),
                "dns.nameserver must not be empty when dns.enable is true"
            );
        }
        let mut needs_proxy_bootstrap = dns.respect_rules;
        for (field, entries) in [
            ("dns.nameserver", &dns.nameserver),
            ("dns.fallback", &dns.fallback),
        ] {
            for entry in entries {
                if parse_dns_entry(field, entry, DnsEntryMode::Normal)?.uses_proxy {
                    needs_proxy_bootstrap = true;
                }
            }
        }
        for (key, entries) in &dns.nameserver_policy {
            validate_domain_matcher("dns.nameserver-policy", key)?;
            for entry in entries {
                if parse_dns_entry("dns.nameserver-policy", entry, DnsEntryMode::Normal)?.uses_proxy
                {
                    needs_proxy_bootstrap = true;
                }
            }
        }
        for entry in &dns.default_nameserver {
            parse_dns_entry("dns.default-nameserver", entry, DnsEntryMode::PureIp)?;
        }
        for entry in &dns.proxy_server_nameserver {
            parse_dns_entry(
                "dns.proxy-server-nameserver",
                entry,
                DnsEntryMode::BootstrapDirect,
            )?;
        }
        for (key, entries) in &dns.proxy_server_nameserver_policy {
            validate_domain_matcher("dns.proxy-server-nameserver-policy", key)?;
            for entry in entries {
                parse_dns_entry(
                    "dns.proxy-server-nameserver-policy",
                    entry,
                    DnsEntryMode::BootstrapDirect,
                )?;
            }
        }
        for entry in &dns.direct_nameserver {
            parse_dns_entry(
                "dns.direct-nameserver",
                entry,
                DnsEntryMode::BootstrapDirect,
            )?;
        }
        if !dns.proxy_server_nameserver_policy.is_empty() {
            anyhow::ensure!(
                !dns.proxy_server_nameserver.is_empty(),
                "dns.proxy-server-nameserver-policy requires a non-empty \
                 dns.proxy-server-nameserver"
            );
        }
        if needs_proxy_bootstrap {
            anyhow::ensure!(
                !dns.proxy_server_nameserver.is_empty(),
                "dns.proxy-server-nameserver must not be empty when respect-rules or a \
                 proxy/#RULES DNS fragment is configured"
            );
        }
        if dns.fallback_filter.geoip {
            let code = dns.fallback_filter.geoip_code.trim();
            anyhow::ensure!(!code.is_empty(), "dns.fallback-filter.geoip-code is empty");
            let has_table = self
                .routing
                .geoip
                .keys()
                .any(|key| key.eq_ignore_ascii_case(code));
            if !has_table && dns.fallback.is_empty() {
                anyhow::bail!("dns.fallback-filter.geoip requires routing.geoip table {code}");
            }
        }
        for cidr in &dns.fallback_filter.ipcidr {
            parse_cidr("dns.fallback-filter.ipcidr", cidr)?;
        }
        for domain in &dns.fallback_filter.domain {
            validate_domain_matcher("dns.fallback-filter.domain", domain)?;
        }
        validate_fake_ip_range(&dns.fake_ip_range)?;
        anyhow::ensure!(dns.fake_ip_ttl >= 1, "dns.fake-ip-ttl must be at least 1");
        for entry in &dns.fake_ip_filter {
            validate_domain_matcher("dns.fake-ip-filter", entry)?;
        }
        Ok(())
    }

    fn validate_sniffer(&self) -> Result<()> {
        let sniffer = &self.sniffer;
        for (name, protocol, defaults) in [
            ("TLS", &sniffer.sniff.tls, &[443u16][..]),
            ("HTTP", &sniffer.sniff.http, &[80u16][..]),
        ] {
            for port in protocol.ports_or(defaults) {
                anyhow::ensure!(port != 0, "sniffer.sniff.{name}.ports contains 0");
            }
        }
        for domain in sniffer
            .skip_domain
            .iter()
            .chain(sniffer.force_domain.iter())
        {
            validate_domain_matcher("sniffer domain matcher", domain)?;
        }
        for cidr in sniffer
            .skip_src_address
            .iter()
            .chain(sniffer.skip_dst_address.iter())
        {
            parse_cidr("sniffer address matcher", cidr)?;
        }
        Ok(())
    }
}

fn validate_iface(field: &str, name: &str) -> Result<()> {
    anyhow::ensure!(!name.is_empty(), "{field} is empty");
    anyhow::ensure!(name.len() < 16, "{field} {name} is longer than 15 bytes");
    anyhow::ensure!(
        !name.contains(['/', ' ', '\t', '\0']),
        "{field} {name} has an invalid character"
    );
    anyhow::ensure!(
        name != "." && name != "..",
        "{field} {name} is not an interface"
    );
    Ok(())
}

/// Checks one endpoint in isolation. Imports use it to drop a single entry the core would
/// refuse instead of persisting a document the next start cannot load.
pub(crate) fn validate_server(label: &str, server: &ServerConfig) -> Result<()> {
    let (host, port) =
        split_host_port(&server.address).with_context(|| format!("{label} address"))?;
    anyhow::ensure!(port != 0, "{label}: port is 0");
    anyhow::ensure!(!host.trim().is_empty(), "{label}: address has no host");
    match &server.transport {
        TransportConfig::Reality {
            server_name,
            server_public_key,
            private_key,
            short_id,
            path,
            uuid,
        } => {
            anyhow::ensure!(
                !server_name.trim().is_empty(),
                "{label}: server_name is empty"
            );
            // The pool runs `XhttpConfig::validate` on this value; refusing it here keeps a
            // document the core cannot build a pool from off disk.
            anyhow::ensure!(
                path.starts_with('/')
                    && !path.contains("..")
                    && !path.contains('?')
                    && !path.contains('#')
                    && !path.chars().any(|ch| ch.is_ascii_whitespace()),
                "{label}: XHTTP path must be absolute without '..', '?', '#' or whitespace"
            );
            // The core decodes exactly this material when it builds its pool, so a key that
            // would fail there is refused here: a document written with one leaves the device
            // without a tunnel on every start, while an imported entry can still be skipped.
            xp_transport::keys::reality_material(server_public_key, private_key, short_id)
                .map_err(|error| anyhow::anyhow!("{label}: {error}"))?;
            uuid.parse::<uuid::Uuid>()
                .with_context(|| format!("{label}: uuid is not a uuid"))?;
        }
        TransportConfig::Ss2022 {
            server_psk,
            user_psk,
        } => {
            xp_transport::keys::ss2022_material(server_psk, user_psk)
                .map_err(|error| anyhow::anyhow!("{label}: {error}"))?;
        }
        TransportConfig::Hysteria2 {
            server_name, auth, ..
        } => {
            anyhow::ensure!(!auth.is_empty(), "{label}: auth is empty");
            anyhow::ensure!(
                !server_name.trim().is_empty(),
                "{label}: server_name is empty"
            );
            anyhow::ensure!(
                server.dialer_proxy.is_none(),
                "{label}: hysteria2 does not support dialer_proxy TCP chaining"
            );
        }
    }
    if let Some(dp) = &server.dialer_proxy {
        anyhow::ensure!(!dp.trim().is_empty(), "{label}: dialer_proxy is empty");
    }
    Ok(())
}

/// Splits `host:port`, accepting a bracketed IPv6 literal.
pub fn split_host_port(address: &str) -> Result<(String, u16)> {
    let (host, port) = if let Some(rest) = address.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .context("address has no closing bracket")?;
        (host, tail.strip_prefix(':').context("address has no port")?)
    } else {
        address.rsplit_once(':').context("address has no port")?
    };
    let port: u16 = port
        .parse()
        .with_context(|| format!("{address}: port {port} is not a number"))?;
    Ok((host.to_owned(), port))
}

/// Ensures the client document has a REALITY private key, generating one when absent.
pub(crate) fn ensure_client_key(config: &mut ClientConfig) -> Result<String> {
    if let Some(key) = &config.reality_private_key
        && key.len() >= 32
    {
        return Ok(key.clone());
    }
    use base64::Engine as _;
    let mut raw = [0u8; 32];
    {
        use std::io::Read;
        let mut file = std::fs::File::open("/dev/urandom").context("open /dev/urandom")?;
        file.read_exact(&mut raw).context("read /dev/urandom")?;
    }
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    config.reality_private_key = Some(key.clone());
    Ok(key)
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
