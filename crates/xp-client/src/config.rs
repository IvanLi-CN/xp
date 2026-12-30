//! Client configuration document (ADR 0051).

use crate::dispatch::{DnsRoute, RoutingSnapshot};
use crate::ingress_config::validate_ingress_config;
pub use crate::ingress_config::{ClientIngressConfig, ClientIngressMode};
use crate::policy_groups::{HealthRegistry, PolicyContext, PolicyEndpoint};
use crate::profile::ResourceProfile;
use crate::routing::{CompiledRouting, PolicyTarget, RoutingConfig, RoutingMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use xp_transport::{
    DialOptions, Hysteria2Spec, InterfaceSocketProtector, Pool, RealitySpec, SocketProtector,
    Ss2022Spec, TransportSpec,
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
}

/// Read-only quota metadata carried by `/api/sub/{token}/xp-client`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionQuota {
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub usage_included: bool,
    #[serde(default)]
    pub limits: Vec<ProjectionQuotaLimit>,
}

/// Per-node quota ceiling displayed read-only by clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionQuotaLimit {
    pub node_id: String,
    pub quota_limit_bytes: u64,
    pub quota_reset: ProjectedQuotaReset,
}

/// Mirrors the cluster `NodeQuotaReset` wire contract without cross-crate dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum ProjectedQuotaReset {
    Unlimited {
        #[serde(default)]
        tz_offset_minutes: Option<i16>,
    },
    Monthly {
        day_of_month: u8,
        #[serde(default)]
        tz_offset_minutes: Option<i16>,
    },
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
pub struct DnsConfig {
    pub upstream: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_upstream: Option<String>,
    pub cache_entries: usize,
}

impl DnsConfig {
    /// Returns the DNS endpoint used for direct/protected bootstrap lookups.
    pub fn effective_bootstrap_addr(&self) -> Result<SocketAddr> {
        let raw = self
            .bootstrap_upstream
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.upstream.as_str());
        let addr = raw
            .parse::<SocketAddr>()
            .with_context(|| format!("dns bootstrap upstream {raw} is not host:port"))?;
        anyhow::ensure!(addr.port() != 0, "dns bootstrap upstream port is 0");
        Ok(addr)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub address: String,
    pub transport: TransportConfig,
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
    /// Server/transport fingerprint per endpoint id. Credentials are hashed so a rule-only
    /// activation can keep health while a changed endpoint drops it.
    pub(crate) fn endpoint_fingerprints(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for endpoint in &self.endpoints {
            out.insert(endpoint.id.clone(), server_fingerprint(&endpoint.server));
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
        self.compile_routing_with(profile.max_rules())?;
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
            (16..=65_536).contains(&self.dns.cache_entries),
            "dns.cache_entries {} is outside 16..65536",
            self.dns.cache_entries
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
            self.dns.cache_entries <= profile.max_dns_cache_entries(),
            "dns.cache_entries {} exceeds the {} profile ceiling of {}; \
             lower it or use a profile with a higher ceiling",
            self.dns.cache_entries,
            profile.name(),
            profile.max_dns_cache_entries()
        );
        let upstream = self
            .dns
            .upstream
            .parse::<SocketAddr>()
            .with_context(|| format!("dns.upstream {} is not host:port", self.dns.upstream))?;
        anyhow::ensure!(upstream.port() != 0, "dns.upstream port is 0");
        // The core forwards DNS through its own tunnel, so a loopback upstream would send
        // every query back into this responder.
        anyhow::ensure!(
            !upstream.ip().is_loopback(),
            "dns.upstream {} is loopback",
            upstream
        );
        let bootstrap = self.dns.effective_bootstrap_addr()?;
        anyhow::ensure!(
            !bootstrap.ip().is_loopback() || self.dns.bootstrap_upstream.is_some(),
            "dns.bootstrap_upstream {} is loopback",
            bootstrap
        );
        if let Some(iface) = &self.wan_iface {
            validate_iface("wan_iface", iface)?;
        }
        if let Some(ingress) = &self.ingress {
            validate_ingress_config(ingress)?;
        }
        if let Some(server) = &self.server {
            validate_server("server", server)?;
        }
        for endpoint in &self.endpoints {
            validate_server(&endpoint.name, &endpoint.server)?;
        }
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
        }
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

/// Resolves the configured server address through the WAN path.
///
/// A literal socket address is used as is. A host name is resolved with a plaintext
/// query to `dns.upstream` bound to the WAN interface: the router's own resolver points
/// back at this client, so the system resolver cannot answer this lookup.
pub async fn resolve_address(config: &ClientConfig, address: &str) -> Result<SocketAddr> {
    let protector = config_protector(config, None)?;
    resolve_address_protected(config, address, protector.as_deref()).await
}

pub(crate) async fn resolve_address_protected(
    config: &ClientConfig,
    address: &str,
    protector: Option<&dyn SocketProtector>,
) -> Result<SocketAddr> {
    let upstream = config.dns.effective_bootstrap_addr()?;
    let allow_system =
        protector.is_none() && config.wan_iface.is_none() && config.ingress.is_some();
    resolve_address_with_upstream(address, upstream, protector, allow_system).await
}

pub(crate) async fn resolve_address_with_upstream(
    address: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    allow_system_fallback: bool,
) -> Result<SocketAddr> {
    if let Ok(addr) = address.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let (host, port) = split_host_port(address)?;
    match crate::dns::resolve_host_protected(&host, upstream, protector).await {
        Ok(addresses) => {
            let address = *addresses
                .first()
                .with_context(|| format!("no address for {host}"))?;
            // This is the only lookup that leaves the tunnel, so it is the only one recorded.
            crate::client_log::info(format!("bootstrap {host} -> {address} via {upstream}"));
            Ok(SocketAddr::new(address, port))
        }
        Err(udp_err) if allow_system_fallback => {
            let resolved = tokio::net::lookup_host((host.as_str(), port))
                .await
                .with_context(|| format!("resolve {host} (bootstrap failed: {udp_err})"))?
                .next()
                .with_context(|| format!("no address for {host}"))?;
            crate::client_log::info(format!("bootstrap {host} -> {resolved} via system"));
            Ok(resolved)
        }
        Err(udp_err) => Err(udp_err).with_context(|| format!("resolve {host}")),
    }
}

fn config_protector(
    config: &ClientConfig,
    explicit: Option<&Arc<dyn SocketProtector>>,
) -> Result<Option<Arc<dyn SocketProtector>>> {
    if let Some(protector) = explicit {
        return Ok(Some(Arc::clone(protector)));
    }
    match config.wan_iface.as_deref() {
        Some(iface) => Ok(Some(Arc::new(InterfaceSocketProtector::new(iface)?))),
        None => Ok(None),
    }
}

/// Builds the outbound pool for the configured transport.
pub fn build_pool(
    config: &ClientConfig,
    server: &ServerConfig,
    remote: SocketAddr,
) -> Result<Pool> {
    let protector = config_protector(config, None)?;
    build_pool_with_protector(server, remote, protector)
}

pub(crate) fn build_pool_with_protector(
    server: &ServerConfig,
    remote: SocketAddr,
    protector: Option<Arc<dyn SocketProtector>>,
) -> Result<Pool> {
    let spec = match &server.transport {
        TransportConfig::Reality {
            server_name,
            server_public_key,
            private_key,
            short_id,
            path,
            uuid,
        } => TransportSpec::Reality(Box::new(RealitySpec {
            remote,
            server_name: server_name.clone(),
            server_public_key: server_public_key.clone(),
            private_key: private_key.clone(),
            short_id: short_id.clone(),
            path: path.clone(),
            uuid: uuid.parse().context("reality uuid")?,
            xmux: xp_transport::XmuxSettings {
                max_connections: 4,
                max_concurrency: 16,
                c_max_reuse_times: 0,
                h_max_request_times: 128,
                h_max_reusable_secs: 300,
                h_keep_alive_period: 10,
            },
        })),
        TransportConfig::Ss2022 {
            server_psk,
            user_psk,
        } => TransportSpec::Ss2022(Ss2022Spec {
            remote,
            server_psk: server_psk.clone(),
            user_psk: user_psk.clone(),
        }),
        TransportConfig::Hysteria2 {
            server_name,
            auth,
            cert_pin_sha256,
            obfs_password,
            allow_insecure,
        } => TransportSpec::Hysteria2(Hysteria2Spec {
            remote,
            server_name: server_name.clone(),
            auth: auth.clone(),
            cert_pin_sha256: cert_pin_sha256.clone(),
            obfs_password: obfs_password.clone(),
            allow_insecure: *allow_insecure,
        }),
    };
    let options = DialOptions {
        bind_iface: None,
        protector,
    };
    Pool::new(spec, options).map_err(|error| anyhow::anyhow!("{error}"))
}

/// Builds the hot-swappable routing snapshot the core prepares and activates.
///
/// Only a policy that can select `PROXY` resolves and builds a transport pool. `direct` (and a
/// direct-only rule set) can start without any configured endpoint.
pub async fn build_routing_snapshot(
    config: &ClientConfig,
    profile: ResourceProfile,
) -> Result<RoutingSnapshot> {
    build_routing_snapshot_with_protector(config, profile, None, None).await
}

/// Builds a snapshot while adopting the previous generation's health registry when supplied.
pub(crate) async fn build_routing_snapshot_with_health(
    config: &ClientConfig,
    profile: ResourceProfile,
    health: Option<Arc<HealthRegistry>>,
) -> Result<RoutingSnapshot> {
    build_routing_snapshot_with_protector(config, profile, health, None).await
}

/// Builds a snapshot with an explicit cross-platform outbound [`SocketProtector`].
pub async fn build_routing_snapshot_with_protector(
    config: &ClientConfig,
    profile: ResourceProfile,
    health: Option<Arc<HealthRegistry>>,
    explicit_protector: Option<Arc<dyn SocketProtector>>,
) -> Result<RoutingSnapshot> {
    let protector = config_protector(config, explicit_protector.as_ref())?;
    let dns_upstream = config.dns.effective_bootstrap_addr()?;
    let endpoint_fingerprints = config.endpoint_fingerprints();
    let mut compiled = config.compile_routing_with(profile.max_rules())?;
    compiled
        .groups
        .set_endpoint_fingerprints(endpoint_fingerprints.clone());
    if let Some(health) = health {
        compiled.groups.adopt_health(health);
    }
    let selected_id = config.effective_selected_id();
    let selected_endpoint = config.active_server().ok().map(|_| selected_id.clone());
    let mut pools = HashMap::new();
    let mut key_parts = BTreeMap::new();
    let mut skipped = std::collections::BTreeSet::new();
    let allow_system =
        protector.is_none() && config.wan_iface.is_none() && config.ingress.is_some();
    let mut resolved_cache: HashMap<String, std::result::Result<std::net::IpAddr, String>> =
        HashMap::new();
    if compiled.requires_proxy(config.routing.mode) {
        let mut needed = compiled.needed_endpoints(config.routing.mode);
        let mut strict = compiled.required_endpoints(config.routing.mode);
        let mut selected_added = match config.routing.mode {
            RoutingMode::Rule => {
                needed.insert(selected_id.clone());
                if config.routing.proxy_groups.is_empty() {
                    strict.insert(selected_id.clone());
                }
                true
            }
            _ => false,
        };
        loop {
            let ids: Vec<String> = std::mem::take(&mut needed).into_iter().collect();
            let mut to_resolve = std::collections::BTreeSet::new();
            for id in &ids {
                let server = if id.is_empty() {
                    config.active_server().ok()
                } else {
                    config
                        .endpoints
                        .iter()
                        .find(|e| e.id == *id)
                        .map(|e| &e.server)
                };
                if let Some(server) = server
                    && server.address.parse::<SocketAddr>().is_err()
                    && let Ok((host, _)) = split_host_port(&server.address)
                {
                    let key = host.to_ascii_lowercase();
                    if !resolved_cache.contains_key(&key) {
                        to_resolve.insert(key);
                    }
                }
            }
            let mut join_set = tokio::task::JoinSet::new();
            for host in to_resolve {
                let prot = protector.clone();
                join_set.spawn(async move {
                    let probe_addr = format!("{host}:443");
                    let res = resolve_address_with_upstream(
                        &probe_addr,
                        dns_upstream,
                        prot.as_deref(),
                        allow_system,
                    )
                    .await
                    .map(|sa| sa.ip())
                    .map_err(|err| format!("{err:#}"));
                    (host, res)
                });
            }
            while let Some(joined) = join_set.join_next().await {
                if let Ok((host, res)) = joined {
                    resolved_cache.insert(host, res);
                }
            }
            for id in ids {
                let (server, label) = if id.is_empty() {
                    match config.active_server() {
                        Ok(server) => (server, String::new()),
                        Err(error) if strict.contains(&id) => return Err(error),
                        Err(_) => continue,
                    }
                } else {
                    let Some(endpoint) = config.endpoints.iter().find(|endpoint| endpoint.id == id)
                    else {
                        anyhow::ensure!(
                            !strict.contains(&id),
                            "endpoint {id} referenced by routing is missing"
                        );
                        continue;
                    };
                    (&endpoint.server, endpoint.id.clone())
                };
                let remote = if let Ok(literal) = server.address.parse::<SocketAddr>() {
                    literal
                } else {
                    let (host, port) = match split_host_port(&server.address) {
                        Ok(pair) => pair,
                        Err(error) if strict.contains(&id) => {
                            return Err(error).with_context(|| {
                                format!("resolve endpoint {id} ({})", server.address)
                            });
                        }
                        Err(error) => {
                            let addr = &server.address;
                            crate::client_log::warn(format!(
                                "skip endpoint {id} ({addr}): {error}"
                            ));
                            skipped.insert(id);
                            continue;
                        }
                    };
                    match resolved_cache.get(&host.to_ascii_lowercase()) {
                        Some(Ok(ip)) => SocketAddr::new(*ip, port),
                        Some(Err(msg)) if strict.contains(&id) => {
                            return Err(anyhow::anyhow!("{msg}")).with_context(|| {
                                format!("resolve endpoint {id} ({})", server.address)
                            });
                        }
                        Some(Err(msg)) => {
                            let addr = &server.address;
                            crate::client_log::warn(format!("skip endpoint {id} ({addr}): {msg}"));
                            skipped.insert(id);
                            continue;
                        }
                        None => {
                            skipped.insert(id);
                            continue;
                        }
                    }
                };
                let pool = match build_pool_with_protector(server, remote, protector.clone()) {
                    Ok(pool) => pool,
                    Err(error) if strict.contains(&id) => {
                        return Err(error).with_context(|| format!("build endpoint {id} pool"));
                    }
                    Err(error) => {
                        crate::client_log::warn(format!("skip endpoint {id}: {error}"));
                        skipped.insert(id);
                        continue;
                    }
                };
                key_parts.insert(id.clone(), format!("{label}={}", server.address));
                pools.insert(id, Arc::new(pool));
            }
            compiled.groups.exclude_unavailable(&skipped);
            if !selected_added
                && config.routing.mode == RoutingMode::Global
                && compiled
                    .groups
                    .can_select_proxy(&PolicyTarget::Group("GLOBAL".to_owned()))
            {
                selected_added = true;
                if pools.contains_key(&selected_id) {
                    break;
                }
                needed.insert(selected_id.clone());
                strict.insert(selected_id.clone());
                continue;
            }
            break;
        }
    } else {
        compiled.groups.exclude_unavailable(&skipped);
    }
    let mut snapshot = RoutingSnapshot {
        mode: config.routing.mode,
        rules: compiled,
        pools,
        selected_endpoint,
        wan_iface: config.wan_iface.clone(),
        protector,
        dns_upstream,
        endpoint_key: None,
        endpoint_fingerprints,
        endpoint_labels: crate::daemon_util::endpoint_labels(config),
    };
    let dns_key = match snapshot.dns_route() {
        DnsRoute::Direct => "direct".to_owned(),
        DnsRoute::Reject => "reject".to_owned(),
        DnsRoute::Endpoint(id) => key_parts.get(&id).cloned().unwrap_or(id),
    };
    snapshot.endpoint_key = Some(format!("dns={dns_key}"));
    Ok(snapshot)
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
