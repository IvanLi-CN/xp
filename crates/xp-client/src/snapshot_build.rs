//! Outbound address resolution, transport pool creation, and hot-swappable snapshot building.

use super::{ClientConfig, Endpoint, ServerConfig, TransportConfig, split_host_port};
use crate::dispatch::{DnsRoute, RoutingSnapshot, direct_connect_addresses_with_timeout};
use crate::policy_groups::{CompiledGroups, HealthRegistry};
use crate::profile::ResourceProfile;
use crate::routing::{PolicyTarget, ResolvedTarget, RoutingMode};
use anyhow::{Context, Result, bail};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use xp_transport::{
    DialFuture, DialOptions, Hysteria2Spec, InterfaceSocketProtector, Pool, RealitySpec,
    SocketProtector, Ss2022Spec, StreamDialer, Target, TransportError, TransportSpec,
};

pub(crate) const MAX_DIALER_CHAIN_DEPTH: usize = 4;

tokio::task_local! {
    static DIALER_HOP_DEPTH: Cell<usize>;
}

/// Validates that every `dialer_proxy` resolves and forms an acyclic chain within max depth.
pub(crate) fn validate_dialer_proxy_graph(
    endpoints: &[Endpoint],
    groups: &CompiledGroups,
) -> Result<()> {
    let by_id: BTreeMap<&str, &Endpoint> =
        endpoints.iter().map(|ep| (ep.id.as_str(), ep)).collect();
    let mut visiting = BTreeSet::new();
    let mut heights = BTreeMap::new();
    for ep in endpoints {
        if ep.server.dialer_proxy.is_some() {
            visit_dialer_endpoint(
                ep.id.as_str(),
                &by_id,
                groups,
                &mut visiting,
                &mut heights,
                0,
            )?;
        }
    }
    Ok(())
}

fn lookup_dialer_target(raw: &str, groups: &CompiledGroups) -> Option<PolicyTarget> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("DIRECT") {
        return Some(PolicyTarget::Direct);
    }
    groups.lookup(trimmed)
}

fn visit_dialer_endpoint<'a>(
    id: &'a str,
    by_id: &BTreeMap<&'a str, &'a Endpoint>,
    groups: &CompiledGroups,
    visiting: &mut BTreeSet<&'a str>,
    heights: &mut BTreeMap<&'a str, usize>,
    depth: usize,
) -> Result<usize> {
    if depth > MAX_DIALER_CHAIN_DEPTH {
        bail!("dialer-proxy chain exceeds maximum depth {MAX_DIALER_CHAIN_DEPTH} at '{id}'");
    }
    if let Some(&height) = heights.get(id) {
        if depth.saturating_add(height) > MAX_DIALER_CHAIN_DEPTH {
            bail!("dialer-proxy chain exceeds maximum depth {MAX_DIALER_CHAIN_DEPTH} at '{id}'");
        }
        return Ok(height);
    }
    let Some(ep) = by_id.get(id).copied() else {
        return Ok(0);
    };
    let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
        heights.insert(id, 0);
        return Ok(0);
    };
    if !visiting.insert(id) {
        bail!("dialer-proxy cycle involving endpoint '{}'", ep.name);
    }
    let target = lookup_dialer_target(raw_dp, groups).with_context(|| {
        format!(
            "endpoint '{}' references unknown dialer_proxy '{raw_dp}'",
            ep.name
        )
    })?;
    let mut max_child = 0usize;
    if !matches!(target, PolicyTarget::Direct) {
        let mut reachable = BTreeSet::new();
        groups.collect_endpoints(&target, &mut reachable);
        for hop_id in reachable {
            if let Some((key, _)) = by_id.get_key_value(hop_id.as_str()) {
                let child =
                    visit_dialer_endpoint(key, by_id, groups, visiting, heights, depth + 1)?;
                max_child = max_child.max(child);
            }
        }
    }
    visiting.remove(id);
    let height = max_child.saturating_add(1);
    if depth.saturating_add(height) > MAX_DIALER_CHAIN_DEPTH {
        bail!(
            "dialer-proxy chain exceeds maximum depth {MAX_DIALER_CHAIN_DEPTH} at '{}'",
            ep.name
        );
    }
    heights.insert(id, height);
    Ok(height)
}

struct DialerRegistry {
    groups: CompiledGroups,
    pools: HashMap<String, std::sync::Weak<Pool>>,
}

#[derive(Clone)]
struct DialerProxyResolver {
    target: PolicyTarget,
    registry: Arc<OnceLock<DialerRegistry>>,
    protector: Option<Arc<dyn SocketProtector>>,
    dns_upstream: SocketAddr,
    allow_system_dns: bool,
}

impl std::fmt::Debug for DialerProxyResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialerProxyResolver")
            .field("target", &self.target)
            .finish()
    }
}

impl StreamDialer for DialerProxyResolver {
    fn dial(&self, target: Target) -> DialFuture<'_> {
        let this = self.clone();
        Box::pin(async move {
            let depth = DIALER_HOP_DEPTH.try_with(|c| c.get()).unwrap_or(0);
            if depth >= MAX_DIALER_CHAIN_DEPTH {
                return Err(TransportError::Connect(
                    "dialer-proxy chain depth limit exceeded".into(),
                ));
            }
            let Some(reg) = this.registry.get() else {
                return Err(TransportError::Connect(
                    "dialer-proxy registry not initialized".into(),
                ));
            };
            let decision = reg.groups.resolve_target_with_chain(&this.target);
            match decision.target {
                ResolvedTarget::Direct => {
                    let addresses = resolve_direct_dialer_addresses(
                        &target,
                        this.dns_upstream,
                        this.protector.as_deref(),
                        this.allow_system_dns,
                    )
                    .await
                    .map_err(|err| TransportError::Connect(err.to_string()))?;
                    let total_budget = std::time::Duration::from_secs(5);
                    let per_addr_timeout = if addresses.len() <= 1 {
                        total_budget
                    } else {
                        let divisor = u32::try_from(addresses.len().min(5)).unwrap_or(5);
                        (total_budget / divisor).max(std::time::Duration::from_millis(1_000))
                    };
                    direct_connect_addresses_with_timeout(
                        &addresses,
                        &target.host,
                        this.protector.as_deref(),
                        per_addr_timeout,
                        Some(total_budget),
                    )
                    .await
                    .map_err(|err| TransportError::Connect(err.to_string()))
                }
                ResolvedTarget::Reject | ResolvedTarget::Proxy => {
                    Err(TransportError::Connect("dialer-proxy rejected".into()))
                }
                ResolvedTarget::Endpoint(hop_id) => {
                    let Some(pool) = reg.pools.get(&hop_id).and_then(std::sync::Weak::upgrade)
                    else {
                        return Err(TransportError::Connect(format!(
                            "dialer-proxy hop pool '{hop_id}' is unavailable"
                        )));
                    };
                    let res = DIALER_HOP_DEPTH
                        .scope(Cell::new(depth + 1), pool.connect(&target))
                        .await;
                    match res {
                        Ok(flow) => {
                            if !decision.dynamic_groups.is_empty() {
                                reg.groups.on_dial_success(&decision.dynamic_groups);
                            }
                            Ok(flow)
                        }
                        Err(TransportError::TargetRejected(msg)) => {
                            if !decision.dynamic_groups.is_empty() {
                                reg.groups.on_dial_success(&decision.dynamic_groups);
                            }
                            Err(TransportError::Connect(format!(
                                "dialer-proxy target rejected: {msg}"
                            )))
                        }
                        Err(err) => {
                            if !decision.dynamic_groups.is_empty() {
                                reg.groups.on_dial_failed(
                                    &decision.dynamic_groups,
                                    &err.to_string(),
                                    std::time::Instant::now(),
                                );
                            }
                            Err(err)
                        }
                    }
                }
            }
        })
    }
}

async fn resolve_direct_dialer_addresses(
    target: &Target,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    allow_system_fallback: bool,
) -> std::io::Result<Vec<SocketAddr>> {
    let bare = target
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&target.host);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, target.port)]);
    }
    match crate::dns::resolve_host_protected(bare, upstream, protector).await {
        Ok(ips) if !ips.is_empty() => Ok(ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, target.port))
            .collect()),
        Ok(_) | Err(_) if allow_system_fallback => {
            let list: Vec<SocketAddr> = tokio::net::lookup_host((bare, target.port))
                .await?
                .collect();
            if list.is_empty() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no address for {bare}"),
                ))
            } else {
                Ok(list)
            }
        }
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no address for {bare}"),
        )),
        Err(err) => Err(err),
    }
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
    let upstream = config
        .dns
        .effective_bootstrap_addr()
        .ok()
        .or_else(|| {
            config
                .dns
                .default_nameserver
                .iter()
                .find_map(|raw| raw.trim().parse::<SocketAddr>().ok())
        })
        .context("no usable DNS bootstrap address configured")?;
    let allow_system =
        protector.is_none() && config.wan_iface.is_none() && config.ingress.is_some();
    resolve_proxy_address_protected(config, address, upstream, protector, allow_system).await
}

async fn proxy_server_upstream_for_host(
    config: &ClientConfig,
    host: &str,
    fallback: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> Result<SocketAddr> {
    let raw = config
        .dns
        .proxy_server_nameserver_policy
        .iter()
        .find(|(pattern, _)| crate::dns_plan::domain_matches(pattern, host))
        .and_then(|(_, servers)| servers.first())
        .or_else(|| config.dns.proxy_server_nameserver.first());
    let Some(raw) = raw else {
        return Ok(fallback);
    };
    let Some(server) = crate::dns_plan::parse_server(raw) else {
        return Ok(fallback);
    };
    if let Ok(ip) = server.host.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, server.port));
    }
    for bootstrap in &config.dns.default_nameserver {
        let Ok(bootstrap) = bootstrap.trim().parse::<SocketAddr>() else {
            continue;
        };
        if let Ok(addresses) =
            crate::dns::resolve_host_protected(&server.host, bootstrap, protector).await
            && let Some(ip) = addresses.first()
        {
            return Ok(SocketAddr::new(*ip, server.port));
        }
    }
    Ok(fallback)
}

async fn resolve_proxy_address_protected(
    config: &ClientConfig,
    address: &str,
    fallback: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    allow_system_fallback: bool,
) -> Result<SocketAddr> {
    if let Ok(addr) = address.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let (host, _) = split_host_port(address)?;
    let upstream = proxy_server_upstream_for_host(config, &host, fallback, protector).await?;
    resolve_address_with_upstream(address, upstream, protector, allow_system_fallback).await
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
    build_pool_with_dialer(server, remote, protector, ResourceProfile::Soft, None, None)
}

fn build_pool_with_dialer(
    server: &ServerConfig,
    remote: SocketAddr,
    protector: Option<Arc<dyn SocketProtector>>,
    profile: ResourceProfile,
    dialer: Option<Arc<dyn StreamDialer>>,
    dial_target: Option<Target>,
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
            xmux: profile.reality_xmux(),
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
        dialer,
        dial_target,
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

fn expand_dialer_dependencies(
    config: &ClientConfig,
    groups: &CompiledGroups,
    needed: &mut BTreeSet<String>,
) {
    let mut queue: Vec<String> = needed.iter().cloned().collect();
    while let Some(id) = queue.pop() {
        let Some(ep) = config.endpoints.iter().find(|e| e.id == id) else {
            continue;
        };
        let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
            continue;
        };
        let Some(target) = lookup_dialer_target(raw_dp, groups) else {
            continue;
        };
        let mut hops = BTreeSet::new();
        groups.collect_dialed(&target, &mut hops);
        for hop in hops {
            if needed.insert(hop.clone()) {
                queue.push(hop);
            }
        }
    }
}

async fn resolve_configured_server(
    config: &ClientConfig,
    entries: &[String],
    protector: Option<&dyn SocketProtector>,
) -> Option<SocketAddr> {
    let raw = entries.first()?;
    let server = crate::dns_plan::parse_server(raw)?;
    if let Ok(ip) = server.host.parse::<std::net::IpAddr>() {
        return Some(SocketAddr::new(ip, server.port));
    }
    for bootstrap in &config.dns.default_nameserver {
        let Ok(bootstrap) = bootstrap.trim().parse::<SocketAddr>() else {
            continue;
        };
        if let Ok(addresses) =
            crate::dns::resolve_host_protected(&server.host, bootstrap, protector).await
            && let Some(ip) = addresses.first()
        {
            return Some(SocketAddr::new(*ip, server.port));
        }
    }
    None
}

async fn resolve_bootstrap_addr(
    config: &ClientConfig,
    protector: Option<&dyn SocketProtector>,
) -> Result<SocketAddr> {
    if let Some(address) =
        resolve_configured_server(config, &config.dns.proxy_server_nameserver, protector).await
    {
        return Ok(address);
    }
    if let Some(address) =
        resolve_configured_server(config, &config.dns.nameserver, protector).await
    {
        return Ok(address);
    }
    config
        .dns
        .effective_bootstrap_addr()
        .ok()
        .or_else(|| {
            config
                .dns
                .default_nameserver
                .iter()
                .find_map(|raw| raw.trim().parse::<SocketAddr>().ok())
        })
        .context("no usable DNS bootstrap address configured")
}

async fn direct_dns_upstream(
    config: &ClientConfig,
    fallback: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> Result<SocketAddr> {
    if let Some(address) =
        resolve_configured_server(config, &config.dns.direct_nameserver, protector).await
    {
        return Ok(address);
    }
    Ok(config
        .dns
        .default_nameserver
        .iter()
        .find_map(|raw| raw.trim().parse::<SocketAddr>().ok())
        .unwrap_or(fallback))
}

/// Builds a snapshot with an explicit cross-platform outbound [`SocketProtector`].
pub async fn build_routing_snapshot_with_protector(
    config: &ClientConfig,
    profile: ResourceProfile,
    health: Option<Arc<HealthRegistry>>,
    explicit_protector: Option<Arc<dyn SocketProtector>>,
) -> Result<RoutingSnapshot> {
    let protector = config_protector(config, explicit_protector.as_ref())?;
    let dns_upstream = resolve_bootstrap_addr(config, protector.as_deref()).await?;
    let direct_dns_upstream =
        direct_dns_upstream(config, dns_upstream, protector.as_deref()).await?;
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
    let dialer_registry: Arc<OnceLock<DialerRegistry>> = Arc::new(OnceLock::new());
    let mut key_parts = BTreeMap::new();
    let mut skipped = BTreeSet::new();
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
            expand_dialer_dependencies(config, &compiled.groups, &mut needed);
            let ids: Vec<String> = std::mem::take(&mut needed).into_iter().collect();
            let mut to_resolve = BTreeSet::new();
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
                    && server.dialer_proxy.is_none()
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
            let resolver_config = Arc::new(config.clone());
            for host in to_resolve {
                let prot = protector.clone();
                let cfg = Arc::clone(&resolver_config);
                join_set.spawn(async move {
                    let probe_addr = format!("{host}:443");
                    let res = resolve_proxy_address_protected(
                        &cfg,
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
                if pools.contains_key(&id) {
                    continue;
                }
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
                let (remote, dialer, dial_target) = if let Some(raw_dp) =
                    server.dialer_proxy.as_deref()
                {
                    let (host, port) = match split_host_port(&server.address) {
                        Ok(pair) => pair,
                        Err(error) if strict.contains(&id) => {
                            return Err(error).with_context(|| {
                                format!("parse endpoint {id} ({})", server.address)
                            });
                        }
                        Err(error) => {
                            crate::client_log::warn(format!("skip endpoint {id}: {error}"));
                            skipped.insert(id);
                            continue;
                        }
                    };
                    let Some(dp_target) = lookup_dialer_target(raw_dp, &compiled.groups) else {
                        let msg = format!("unknown dialer_proxy '{raw_dp}'");
                        anyhow::ensure!(!strict.contains(&id), "endpoint {id}: {msg}");
                        crate::client_log::warn(format!("skip endpoint {id}: {msg}"));
                        skipped.insert(id);
                        continue;
                    };
                    let resolver = DialerProxyResolver {
                        target: dp_target,
                        registry: Arc::clone(&dialer_registry),
                        protector: protector.clone(),
                        dns_upstream: direct_dns_upstream,
                        allow_system_dns: allow_system,
                    };
                    (
                        SocketAddr::from(([0, 0, 0, 0], port)),
                        Some(Arc::new(resolver) as Arc<dyn StreamDialer>),
                        Some(Target::new(host, port)),
                    )
                } else if let Ok(literal) = server.address.parse::<SocketAddr>() {
                    (literal, None, None)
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
                        Some(Ok(ip)) => (SocketAddr::new(*ip, port), None, None),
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
                let pool = match build_pool_with_dialer(
                    server,
                    remote,
                    protector.clone(),
                    profile,
                    dialer,
                    dial_target,
                ) {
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
            // Drop any chained endpoint whose dialer_proxy has no remaining usable hop.
            loop {
                compiled.groups.exclude_unavailable(&skipped);
                let mut newly_skipped = Vec::new();
                for ep in &config.endpoints {
                    if skipped.contains(&ep.id) || !pools.contains_key(&ep.id) {
                        continue;
                    }
                    let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
                        continue;
                    };
                    let Some(target) = lookup_dialer_target(raw_dp, &compiled.groups) else {
                        newly_skipped.push(ep.id.clone());
                        continue;
                    };
                    if compiled.groups.can_reach_direct(&target) {
                        continue;
                    }
                    let mut reachable = BTreeSet::new();
                    compiled
                        .groups
                        .collect_effective_endpoints(&target, &mut reachable);
                    if reachable.iter().all(|hop| skipped.contains(hop)) {
                        newly_skipped.push(ep.id.clone());
                    }
                }
                if newly_skipped.is_empty() {
                    break;
                }
                for id in newly_skipped {
                    anyhow::ensure!(
                        !strict.contains(&id),
                        "endpoint {id} has no available dialer_proxy hops"
                    );
                    pools.remove(&id);
                    skipped.insert(id);
                }
            }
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
    let weak_pools = pools
        .iter()
        .map(|(k, v)| (k.clone(), Arc::downgrade(v)))
        .collect();
    let _ = dialer_registry.set(DialerRegistry {
        groups: compiled.groups.clone(),
        pools: weak_pools,
    });
    let mut snapshot = RoutingSnapshot {
        mode: config.routing.mode,
        rules: compiled,
        pools,
        selected_endpoint,
        wan_iface: config.wan_iface.clone(),
        protector,
        dns_upstream,
        direct_dns_upstream,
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
