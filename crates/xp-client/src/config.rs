//! Client configuration document (ADR 0051).

use crate::dispatch::RoutingSnapshot;
use crate::policy_groups::{PolicyContext, PolicyEndpoint};
use crate::profile::ResourceProfile;
use crate::routing::{CompiledRouting, RoutingConfig};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use xp_transport::{DialOptions, Hysteria2Spec, Pool, RealitySpec, Ss2022Spec, TransportSpec};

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
    /// Routing mode and rules. Absent in older documents, where the default is global.
    #[serde(default)]
    pub routing: RoutingConfig,
}

/// One endpoint imported from a subscription or a share URI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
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
    pub cache_entries: usize,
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
             use --profile soft or lower it",
            self.limits.max_connections,
            profile.name(),
            profile.max_connections()
        );
        anyhow::ensure!(
            self.limits.tcp_buffer_kib <= profile.max_tcp_buffer_kib(),
            "limits.tcp_buffer_kib {} exceeds the {} profile ceiling of {}; \
             use --profile soft or lower it",
            self.limits.tcp_buffer_kib,
            profile.name(),
            profile.max_tcp_buffer_kib()
        );
        anyhow::ensure!(
            self.dns.cache_entries <= profile.max_dns_cache_entries(),
            "dns.cache_entries {} exceeds the {} profile ceiling of {}; \
             use --profile soft or lower it",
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
        if let Some(iface) = &self.wan_iface {
            validate_iface("wan_iface", iface)?;
        }
        let bound = self.wan_iface.is_some();
        if let Some(server) = &self.server {
            validate_server("server", server, bound)?;
        }
        for endpoint in &self.endpoints {
            validate_server(&endpoint.name, &endpoint.server, bound)?;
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
pub(crate) fn validate_server(label: &str, server: &ServerConfig, bound: bool) -> Result<()> {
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
            // The QUIC client cannot bind its socket to the WAN interface, so the
            // binding configured for the other transports cannot be honoured here.
            anyhow::ensure!(
                !bound,
                "{label}: hysteria2 cannot run with wan_iface set; clear wan_iface to use it"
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
    if let Ok(addr) = address.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let (host, port) = split_host_port(address)?;
    let upstream: SocketAddr = config
        .dns
        .upstream
        .parse()
        .with_context(|| format!("dns.upstream {} is not host:port", config.dns.upstream))?;
    let addresses = crate::dns::resolve_host(&host, upstream, config.wan_iface.as_deref())
        .await
        .with_context(|| format!("resolve {host}"))?;
    let address = *addresses
        .first()
        .with_context(|| format!("no address for {host}"))?;
    // This is the only lookup that leaves the tunnel, so it is the only one recorded.
    eprintln!("xp-client: bootstrap {host} -> {address} via {upstream}");
    Ok(SocketAddr::new(address, port))
}

/// Builds the outbound pool for the configured transport.
pub fn build_pool(
    config: &ClientConfig,
    server: &ServerConfig,
    remote: SocketAddr,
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
            xmux: xp_transport::XmuxSettings::default(),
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
        bind_iface: config.wan_iface.clone(),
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
    let compiled = config.compile_routing_with(profile.max_rules())?;
    let selected_id = config.effective_selected_id();
    let selected_endpoint = config.active_server().ok().map(|_| selected_id.clone());
    let mut pools = HashMap::new();
    let mut key_parts = Vec::new();
    if compiled.requires_proxy(config.routing.mode) {
        let mut needed = compiled.needed_endpoints(config.routing.mode);
        if selected_id.is_empty() {
            needed.insert(String::new());
        } else {
            needed.insert(selected_id.clone());
        }
        for id in needed {
            let (server, label) = if id.is_empty() {
                (config.active_server()?, String::new())
            } else {
                let endpoint = config
                    .endpoints
                    .iter()
                    .find(|endpoint| endpoint.id == id)
                    .with_context(|| format!("endpoint {id} referenced by routing is missing"))?;
                (&endpoint.server, endpoint.id.clone())
            };
            let remote = resolve_address(config, &server.address).await?;
            let pool = build_pool(config, server, remote)?;
            key_parts.push(format!("{label}={}", server.address));
            pools.insert(id, Arc::new(pool));
        }
    }
    key_parts.sort();
    let endpoint_key = Some(format!("selected={selected_id};{}", key_parts.join(";")));
    Ok(RoutingSnapshot {
        mode: config.routing.mode,
        rules: compiled,
        pools,
        selected_endpoint,
        wan_iface: config.wan_iface.clone(),
        endpoint_key,
    })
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
mod tests {
    use super::*;

    fn config() -> ClientConfig {
        ClientConfig {
            schema_version: 1,
            wan_iface: Some("wan".into()),
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 256,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                upstream: "1.1.1.1:53".into(),
                cache_entries: 512,
            },
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            projection: None,
            reality_private_key: None,
            routing: RoutingConfig::default(),
        }
    }

    fn hysteria2(address: &str) -> ServerConfig {
        ServerConfig {
            address: address.into(),
            transport: TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        }
    }

    #[test]
    fn accepts_the_shipped_document() {
        config().validate().expect("defaults are valid");
    }

    #[test]
    fn direct_mode_runs_without_an_endpoint_but_global_needs_one() {
        let mut direct = config();
        direct.routing.mode = crate::routing::RoutingMode::Direct;
        direct.wan_iface = None;
        direct.validate().expect("direct document is valid");
        assert!(direct.core_can_run());

        let mut global = direct;
        global.routing.mode = crate::routing::RoutingMode::Global;
        global
            .validate()
            .expect("empty set is still a valid document");
        assert!(!global.core_can_run());
    }

    #[test]
    fn rejects_invalid_local_rules_but_keeps_subscription_diagnostics() {
        let mut invalid = config();
        invalid.routing.rules = vec!["GEOIP,CN,DIRECT".into()];
        assert!(invalid.validate().is_err());

        let mut lenient = config();
        lenient.routing.subscription_rules = vec!["GEOIP,CN,DIRECT".into()];
        lenient.validate().expect("subscription rule is skipped");
        let compiled = lenient.routing.compile().expect("compiles");
        assert_eq!(compiled.diagnostics.len(), 1);
    }

    #[test]
    fn hard_profile_rejects_settings_above_its_ceiling() {
        let mut config = config();
        config.limits.max_connections = 1000;
        config
            .validate_with(ResourceProfile::Soft)
            .expect("soft allows the larger value");
        let error = config
            .validate_with(ResourceProfile::Hard)
            .expect_err("hard must refuse it");
        assert!(
            format!("{error}").contains("hard profile ceiling"),
            "{error}"
        );

        let mut rules = config;
        rules.limits.max_connections = 256;
        rules.routing.rules = vec!["DOMAIN,a.example,DIRECT".into(); 1025];
        assert!(rules.validate_with(ResourceProfile::Hard).is_err());
    }

    #[test]
    fn a_cluster_preference_fills_only_an_unpinned_choice() {
        let mut projected = config();
        projected.endpoints = vec![
            Endpoint {
                id: "a".into(),
                name: "a".into(),
                server: hysteria2("a.example.com:443"),
            },
            Endpoint {
                id: "b".into(),
                name: "b".into(),
                server: hysteria2("b.example.com:443"),
            },
        ];
        projected.projection = Some(ProjectionState {
            generation: "g".into(),
            interval_secs: Some(1800),
            preferred_selected: "b".into(),
        });
        assert_eq!(
            projected.active_server().unwrap().address,
            "b.example.com:443"
        );
        assert_eq!(projected.effective_interval_secs(), Some(1800));

        // The operator's own pick and cycle always win over the cluster's.
        projected.selected = "a".into();
        assert_eq!(
            projected.active_server().unwrap().address,
            "a.example.com:443"
        );
        projected.subscription = Some(SubscriptionConfig {
            url: "https://feed.example.com/sub".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            interval_secs: Some(60),
        });
        assert_eq!(projected.effective_interval_secs(), Some(60));

        // A preference the current set cannot resolve falls back to the first endpoint.
        projected.selected.clear();
        projected.projection = Some(ProjectionState {
            generation: "g".into(),
            interval_secs: None,
            preferred_selected: "gone".into(),
        });
        assert_eq!(
            projected.active_server().unwrap().address,
            "a.example.com:443"
        );
        assert_eq!(projected.effective_interval_secs(), Some(60));
    }

    #[test]
    fn rejects_a_zero_mtu_and_a_zero_connection_cap() {
        let mut broken = config();
        broken.tun.mtu = 0;
        assert!(broken.validate().is_err());

        let mut broken = config();
        broken.limits.max_connections = 0;
        assert!(broken.validate().is_err());
    }

    #[test]
    fn rejects_a_tun_name_the_kernel_cannot_take() {
        let mut broken = config();
        broken.tun.name = "x".repeat(16);
        assert!(broken.validate().is_err());

        let mut broken = config();
        broken.tun.name = "xp/0".into();
        assert!(broken.validate().is_err());
    }

    #[test]
    fn rejects_hysteria2_while_the_wan_binding_is_set() {
        let mut bound = config();
        bound.endpoints.push(Endpoint {
            id: "a".into(),
            name: "hy".into(),
            server: hysteria2("hy.example.com:8443"),
        });
        let error = bound.validate().expect_err("must reject");
        assert!(format!("{error}").contains("wan_iface"), "{error}");

        bound.wan_iface = None;
        bound.validate().expect("valid without the binding");
    }

    #[test]
    fn rejects_a_selection_that_does_not_resolve() {
        let mut broken = config();
        broken.selected = "missing".into();
        broken.endpoints.push(Endpoint {
            id: "a".into(),
            name: "hy".into(),
            server: hysteria2("hy.example.com:8443"),
        });
        broken.wan_iface = None;
        assert!(broken.validate().is_err());
    }

    /// A REALITY endpoint with decodable material, so a test changes one field at a time.
    fn reality(public_key: &str) -> ServerConfig {
        ServerConfig {
            address: "edge.example.com:443".into(),
            transport: TransportConfig::Reality {
                server_name: "edge.example.com".into(),
                server_public_key: public_key.into(),
                private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
                short_id: "0123456789abcdef".into(),
                path: "/xp-xhttp".into(),
                uuid: "00000000-0000-0000-0000-000000000000".into(),
            },
        }
    }

    #[test]
    fn rejects_a_selection_with_no_set_to_resolve_in() {
        let mut broken = config();
        broken.selected = "missing".into();
        let error = broken.validate().expect_err("must reject");
        assert!(format!("{error}").contains("missing"), "{error}");
    }

    #[test]
    fn rejects_key_material_the_core_cannot_decode() {
        // A feed stores whatever its profile carried, so the decoder - not a non-empty check -
        // is what keeps an undecodable key off disk.
        let mut broken = config();
        broken.endpoints.push(Endpoint {
            id: "a".into(),
            name: "edge".into(),
            server: reality("pubkeyA"),
        });
        let error = broken.validate().expect_err("must reject the public key");
        assert!(format!("{error}").contains("edge"), "{error}");

        let mut broken = config();
        broken.endpoints.push(Endpoint {
            id: "a".into(),
            name: "ss".into(),
            server: ServerConfig {
                address: "ss.example.com:8388".into(),
                transport: TransportConfig::Ss2022 {
                    server_psk: "c2hvcnQ=".into(),
                    user_psk: "c2hvcnQ=".into(),
                },
            },
        });
        assert!(broken.validate().is_err());
    }

    #[test]
    fn accepts_the_key_material_the_core_dials_with() {
        let mut good = config();
        good.endpoints.push(Endpoint {
            id: "a".into(),
            name: "edge".into(),
            server: reality("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        });
        good.validate().expect("decodable material");
    }

    #[test]
    fn rejects_an_xhttp_path_the_core_would_refuse() {
        let bad = TransportConfig::Reality {
            server_name: "edge.example.com".into(),
            server_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            short_id: "0123456789abcdef".into(),
            path: "xp-xhttp".into(),
            uuid: "00000000-0000-0000-0000-000000000000".into(),
        };
        let mut server = ServerConfig {
            address: "edge.example.com:443".into(),
            transport: bad,
        };
        let error = validate_server("edge", &server, false).expect_err("relative path");
        assert!(format!("{error}").contains("XHTTP path"), "{error}");
        if let TransportConfig::Reality { path, .. } = &mut server.transport {
            path.clear();
        }
        assert!(validate_server("edge", &server, false).is_err());
    }

    #[test]
    fn splits_bracketed_and_plain_addresses() {
        assert_eq!(
            split_host_port("[2001:db8::1]:443").expect("bracketed"),
            ("2001:db8::1".to_owned(), 443)
        );
        assert_eq!(
            split_host_port("edge.example.com:8443").expect("plain"),
            ("edge.example.com".to_owned(), 8443)
        );
        assert!(split_host_port("edge.example.com").is_err());
    }
}
