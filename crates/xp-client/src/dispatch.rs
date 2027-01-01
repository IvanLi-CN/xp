//! Flow dispatch: every accepted socket becomes one routed outbound flow (ADR 0050).

use crate::dns::Resolver;
use crate::policy_groups::RouteDecision;
use crate::routing::{CompiledRouting, FlowContext, PolicyTarget, ResolvedTarget, RoutingMode};
use arc_swap::ArcSwap;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::net::TcpSocket;
use tokio::sync::Notify;
use xp_transport::{Flow, Pool, SocketProtector, Target};

const DIRECT_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const RULE_DNS_PRIMARY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_800);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsRoute {
    Direct,
    Reject,
    Endpoint(String),
}

/// One complete routing generation: mode, compiled rules, and (when needed) the selected
/// transport pool. Replaced atomically on `Activate`; established flows keep the snapshot they
/// were opened with.
pub struct RoutingSnapshot {
    pub mode: RoutingMode,
    pub rules: CompiledRouting,
    /// Endpoint pools keyed by endpoint id; the legacy single server uses the empty id.
    pub pools: HashMap<String, Arc<Pool>>,
    /// Endpoint selected for the legacy `PROXY` alias and the `GLOBAL` default.
    pub selected_endpoint: Option<String>,
    pub wan_iface: Option<String>,
    /// Cross-platform outbound socket protector applied in TUN mode and direct dials.
    pub protector: Option<Arc<dyn SocketProtector>>,
    /// Controlled bootstrap DNS upstream used when direct dials resolve hostnames under TUN.
    pub dns_upstream: SocketAddr,
    /// Direct-dial resolver upstream from `direct-nameserver` (falls back to bootstrap).
    pub direct_dns_upstream: SocketAddr,
    /// Identifies the selected endpoint without resolving it, so a mode/rule-only change does
    /// not discard the DNS cache while an endpoint replacement still does.
    pub endpoint_key: Option<String>,
    /// Server/transport fingerprint per endpoint id, used to discard stale health state.
    pub endpoint_fingerprints: BTreeMap<String, String>,
    /// Human-readable `name (protocol)` display labels keyed by endpoint id.
    pub endpoint_labels: BTreeMap<String, String>,
}

impl RoutingSnapshot {
    pub fn endpoint_label(&self, id: &str) -> String {
        if id == crate::policy_groups::DIRECT_PROBE_ID {
            return "DIRECT".to_owned();
        }
        if let Some(label) = self.endpoint_labels.get(id) {
            if id.is_empty() {
                return label.clone();
            }
            let short: String = id.chars().take(8).collect();
            return format!("{label} [{short}]");
        }
        id.to_owned()
    }

    pub fn format_target(&self, target: &ResolvedTarget) -> String {
        match target {
            ResolvedTarget::Direct => "DIRECT".to_owned(),
            ResolvedTarget::Reject => "REJECT".to_owned(),
            ResolvedTarget::Proxy => "PROXY".to_owned(),
            ResolvedTarget::Endpoint(id) => self.endpoint_label(id),
        }
    }

    pub fn format_group_member(&self, member: &crate::policy_groups::GroupMember) -> String {
        match member {
            crate::policy_groups::GroupMember::Direct => "DIRECT".to_owned(),
            crate::policy_groups::GroupMember::Reject => "REJECT".to_owned(),
            crate::policy_groups::GroupMember::Proxy => "PROXY".to_owned(),
            crate::policy_groups::GroupMember::Group(name) => name.clone(),
            crate::policy_groups::GroupMember::Endpoint(id) => self.endpoint_label(id),
        }
    }

    pub fn format_dns_route(&self, route: &DnsRoute) -> String {
        match route {
            DnsRoute::Direct => "DIRECT".to_owned(),
            DnsRoute::Reject => "REJECT".to_owned(),
            DnsRoute::Endpoint(id) => self.endpoint_label(id),
        }
    }

    pub fn format_route_context(&self, decision: &RouteDecision) -> String {
        let target = self.format_target(&decision.target);
        if decision.dynamic_groups.is_empty() {
            format!("via={target}")
        } else {
            format!(
                "via={target} groups=[{}]",
                decision.dynamic_groups.join(" -> ")
            )
        }
    }
}

pub(crate) fn log_flow_failure(
    inbound: &str,
    dest: &str,
    domain: Option<&str>,
    snapshot: &RoutingSnapshot,
    decision: &RouteDecision,
    error: &io::Error,
) {
    let err_text = error.to_string();
    let (class, suffix): (std::borrow::Cow<'_, str>, &'static str) =
        if err_text.contains("hysteria2 outbound reconnect is cooling down") {
            ("hy2_cooldown".into(), "")
        } else if err_text.contains("QUIC connection failed") {
            ("quic_failed".into(), "")
        } else if err_text.contains("direct dial timed out") {
            ("direct_timeout".into(), "")
        } else if err_text.contains("target rejected:") {
            ("target_rejected".into(), " (tunnel healthy)")
        } else {
            (err_text.chars().take(48).collect::<String>().into(), "")
        };
    let target = snapshot.format_target(&decision.target);
    let key = format!("flow:{target}:{class}");
    let note = domain.map(|h| format!(" ({h})")).unwrap_or_default();
    let ctx = snapshot.format_route_context(decision);
    crate::client_log::warn_throttled(
        &key,
        std::time::Duration::from_secs(10),
        format!("{inbound} flow to {dest}{note} {ctx} failed: {err_text}{suffix}"),
    );
}

/// Emits one rate-limited flow decision line when `diagnostics.flow_decisions` is enabled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn log_flow_decision(
    inbound: &str,
    src: Option<IpAddr>,
    dst: &str,
    host: Option<&str>,
    sniff_host: Option<&str>,
    sniff_source: Option<&str>,
    resolved: Option<IpAddr>,
    snapshot: &RoutingSnapshot,
    decision: &RouteDecision,
    context: &FlowContext<'_>,
    resolver: &crate::dns::Resolver,
) {
    if !resolver.flow_decisions_enabled() {
        return;
    }
    let Some(suppressed) = flow_limiter()
        .lock()
        .expect("flow limiter")
        .check(Instant::now())
    else {
        return;
    };
    let matched = snapshot.rules.matched_rule(snapshot.mode, context);
    let rule = matched
        .map(|rule| format!("{}:{} \"{}\"", rule.source, rule.line, rule.raw))
        .unwrap_or_else(|| "-".into());
    let src = src.map(|ip| ip.to_string()).unwrap_or_else(|| "-".into());
    let role = match (&decision.target, resolved) {
        (ResolvedTarget::Direct, Some(_)) => "default+direct",
        (ResolvedTarget::Direct, None) => "direct",
        _ => "default",
    };
    let resolved = resolved
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "-".into());
    let suffix = if suppressed > 0 {
        format!(" (+{suppressed} suppressed)")
    } else {
        String::new()
    };
    crate::client_log::warn(format!(
        "flow inbound={inbound} src={src} dst={dst} host={} sniff={} sniff_source={} \
         resolved={resolved} rule={rule} {} dns={role}{suffix}",
        host.unwrap_or("-"),
        sniff_host.unwrap_or("-"),
        sniff_source.unwrap_or("-"),
        snapshot.format_route_context(decision),
    ));
}

struct FlowDecisionLimiter {
    tokens: f64,
    last: Instant,
    suppressed: u64,
}

impl FlowDecisionLimiter {
    const CAPACITY: f64 = 20.0;
    const REFILL_PER_SECOND: f64 = 10.0;

    fn new(now: Instant) -> Self {
        Self {
            tokens: Self::CAPACITY,
            last: now,
            suppressed: 0,
        }
    }

    fn check(&mut self, now: Instant) -> Option<u64> {
        self.check_at(now)
    }

    fn check_at(&mut self, now: Instant) -> Option<u64> {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * Self::REFILL_PER_SECOND).min(Self::CAPACITY);
            self.last = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            let suppressed = self.suppressed;
            self.suppressed = 0;
            Some(suppressed)
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }
}

fn flow_limiter() -> &'static Mutex<FlowDecisionLimiter> {
    static LIMITER: OnceLock<Mutex<FlowDecisionLimiter>> = OnceLock::new();
    LIMITER.get_or_init(|| Mutex::new(FlowDecisionLimiter::new(Instant::now())))
}

impl RoutingSnapshot {
    pub fn decide(&self, context: &FlowContext<'_>) -> ResolvedTarget {
        let target = self.rules.decide(self.mode, context);
        self.resolve_policy_target(&target)
    }

    /// Evaluates routing rules on real traffic, touching visited groups for lazy health checks.
    pub fn decide_routed(&self, context: &FlowContext<'_>) -> RouteDecision {
        let target = self.rules.decide(self.mode, context);
        self.resolve_policy_decision(&target)
    }

    /// Evaluates rules with controlled lazy DNS resolution for non-`no-resolve` IP/GEOIP rules.
    pub async fn decide_async<F, Fut>(
        &self,
        context: FlowContext<'_>,
        resolve: F,
    ) -> (ResolvedTarget, Option<IpAddr>)
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Option<IpAddr>>,
    {
        let (target, dest) = self.rules.decide_async(self.mode, context, resolve).await;
        (self.resolve_policy_target(&target), dest)
    }

    /// Same as [`decide_async`](Self::decide_async) but touches groups for passive dial tracking.
    pub async fn decide_routed_async<F, Fut>(
        &self,
        context: FlowContext<'_>,
        resolve: F,
    ) -> (RouteDecision, Option<IpAddr>)
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Option<IpAddr>>,
    {
        let (target, dest) = self.rules.decide_async(self.mode, context, resolve).await;
        (self.resolve_policy_decision(&target), dest)
    }

    fn resolve_policy_target(&self, target: &PolicyTarget) -> ResolvedTarget {
        match self.rules.resolve(target) {
            ResolvedTarget::Proxy => self
                .selected_endpoint
                .clone()
                .map(ResolvedTarget::Endpoint)
                .unwrap_or(ResolvedTarget::Proxy),
            other => other,
        }
    }

    fn resolve_policy_decision(&self, target: &PolicyTarget) -> RouteDecision {
        let mut decision = self.rules.resolve_with_chain(target);
        if decision.target == ResolvedTarget::Proxy {
            decision.target = self
                .selected_endpoint
                .clone()
                .map(ResolvedTarget::Endpoint)
                .unwrap_or(ResolvedTarget::Proxy);
        }
        decision
    }

    /// Path used for the DNS upstream. Global mode follows the `GLOBAL` group, matching the
    /// data plane; a rejected or unavailable `GLOBAL` selection must not fall back to WAN.
    pub fn dns_route(&self) -> DnsRoute {
        self.dns_route_with_lock().0
    }

    pub(crate) fn dns_route_with_lock(&self) -> (DnsRoute, bool) {
        match self.mode {
            RoutingMode::Direct => (DnsRoute::Direct, false),
            RoutingMode::Global => {
                let route = match self
                    .rules
                    .resolve_readonly(&PolicyTarget::Group("GLOBAL".to_owned()))
                {
                    ResolvedTarget::Endpoint(id) if self.pools.contains_key(&id) => {
                        DnsRoute::Endpoint(id)
                    }
                    ResolvedTarget::Endpoint(_) => DnsRoute::Reject,
                    ResolvedTarget::Proxy => self
                        .selected_endpoint
                        .clone()
                        .filter(|id| self.pools.contains_key(id))
                        .map(DnsRoute::Endpoint)
                        .unwrap_or(DnsRoute::Reject),
                    ResolvedTarget::Direct => DnsRoute::Direct,
                    ResolvedTarget::Reject => DnsRoute::Reject,
                };
                (route, false)
            }
            RoutingMode::Rule => {
                if self.pools.is_empty() {
                    return (DnsRoute::Direct, false);
                }
                match self.rules.groups.preferred_rule_dns_choice(&self.pools) {
                    Some(crate::policy_groups::RuleDnsChoice::Endpoint { id, locked }) => {
                        (DnsRoute::Endpoint(id), locked)
                    }
                    Some(crate::policy_groups::RuleDnsChoice::Reject) => (DnsRoute::Reject, true),
                    None => {
                        let health = self.rules.groups.health();
                        let pick_healthy_if_bad = |id: String| {
                            if health.is_known_unhealthy(&id) {
                                let mut keys: Vec<&String> = self.pools.keys().collect();
                                keys.sort();
                                keys.into_iter()
                                    .find(|cand| health.is_known_healthy(cand))
                                    .cloned()
                                    .unwrap_or(id)
                            } else {
                                id
                            }
                        };
                        match self.rules.default_match_dns_choice(&self.pools) {
                            Some(crate::policy_groups::RuleDnsChoice::Endpoint {
                                id,
                                locked: true,
                            }) => (DnsRoute::Endpoint(id), true),
                            Some(crate::policy_groups::RuleDnsChoice::Endpoint {
                                id,
                                locked: false,
                            }) => (DnsRoute::Endpoint(pick_healthy_if_bad(id)), false),
                            Some(crate::policy_groups::RuleDnsChoice::Reject) => {
                                (DnsRoute::Reject, true)
                            }
                            None => {
                                let route = if let Some(id) = self
                                    .selected_endpoint
                                    .clone()
                                    .filter(|id| self.pools.contains_key(id))
                                {
                                    DnsRoute::Endpoint(pick_healthy_if_bad(id))
                                } else {
                                    let mut keys: Vec<&String> = self.pools.keys().collect();
                                    keys.sort();
                                    keys.iter()
                                        .copied()
                                        .find(|cand| health.is_known_healthy(cand))
                                        .or_else(|| keys.first().copied())
                                        .cloned()
                                        .map(DnsRoute::Endpoint)
                                        .unwrap_or(DnsRoute::Direct)
                                };
                                (route, false)
                            }
                        }
                    }
                }
            }
        }
    }

    fn pool_for(&self, id: &str) -> Option<&Arc<Pool>> {
        self.pools.get(id)
    }

    pub async fn reset_pools(&self) {
        for pool in self.pools.values() {
            pool.reset().await;
        }
    }
}

/// Wraps the shared routing snapshot so the stack and resolver depend on one type.
pub struct Dispatcher {
    snapshot: ArcSwap<RoutingSnapshot>,
    changed: Arc<Notify>,
    resolver: OnceLock<Arc<Resolver>>,
}

impl Dispatcher {
    pub fn new(snapshot: RoutingSnapshot) -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(snapshot),
            changed: Arc::new(Notify::new()),
            resolver: OnceLock::new(),
        }
    }

    /// Attaches the runtime resolver so DIRECT dials use `direct-nameserver(-policy)`.
    pub fn set_resolver(&self, resolver: Arc<Resolver>) {
        let _ = self.resolver.set(resolver);
    }

    /// Installs a new snapshot for subsequent dials. Returns true when the selected endpoint
    /// changed, which is when the resolver's answers must be discarded.
    pub fn replace(&self, snapshot: RoutingSnapshot) -> bool {
        let previous = self.snapshot.load_full();
        let endpoint_changed = previous.endpoint_key != snapshot.endpoint_key;
        self.snapshot.store(Arc::new(snapshot));
        self.changed.notify_one();
        endpoint_changed
    }

    pub fn snapshot(&self) -> Arc<RoutingSnapshot> {
        self.snapshot.load_full()
    }

    pub fn change_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.changed)
    }

    pub async fn reset_pools(&self) {
        self.snapshot.load_full().reset_pools().await;
    }

    /// Opens one routed flow, reporting dial outcomes to dynamic groups and honoring local DNS.
    pub async fn connect_routed_flow(
        self: &Arc<Self>,
        snapshot: &RoutingSnapshot,
        target: &Target,
        decision: &RouteDecision,
        fallback_direct_ip: Option<IpAddr>,
    ) -> io::Result<Flow> {
        match &decision.target {
            ResolvedTarget::Direct => {
                let host = target
                    .host
                    .strip_prefix('[')
                    .and_then(|value| value.strip_suffix(']'))
                    .unwrap_or(&target.host);
                if host.parse::<IpAddr>().is_err()
                    && let Some(resolver) = self.resolver.get()
                {
                    let resolved = resolver.resolve_direct_hosts(host, self).await;
                    if !resolved.is_empty() {
                        let addresses: Vec<SocketAddr> = resolved
                            .into_iter()
                            .map(|ip| SocketAddr::new(ip, target.port))
                            .collect();
                        return direct_connect_addresses_with_timeout(
                            &addresses,
                            host,
                            snapshot.protector.as_deref(),
                            DIRECT_DIAL_TIMEOUT,
                            Some(DIRECT_DIAL_TIMEOUT),
                        )
                        .await;
                    }
                }
                direct_connect_with_fallback(
                    target,
                    fallback_direct_ip,
                    snapshot.protector.as_deref(),
                    snapshot.direct_dns_upstream,
                )
                .await
            }
            ResolvedTarget::Proxy => {
                let id = snapshot
                    .selected_endpoint
                    .as_deref()
                    .ok_or_else(|| io::Error::other("no endpoint configured for proxy traffic"))?;
                let res = connect_pool(snapshot, id, target).await;
                self.handle_pool_dial_result(snapshot, &decision.dynamic_groups, res)
            }
            ResolvedTarget::Endpoint(id) => {
                let res = connect_pool(snapshot, id, target).await;
                self.handle_pool_dial_result(snapshot, &decision.dynamic_groups, res)
            }
            ResolvedTarget::Reject => Err(io::Error::other("flow rejected by policy")),
        }
    }

    pub(crate) fn handle_pool_dial_result(
        &self,
        snapshot: &RoutingSnapshot,
        dynamic_groups: &[String],
        res: Result<Flow, xp_transport::TransportError>,
    ) -> io::Result<Flow> {
        match res {
            Ok(flow) => {
                if !dynamic_groups.is_empty() {
                    snapshot.rules.groups.on_dial_success(dynamic_groups);
                }
                Ok(flow)
            }
            Err(xp_transport::TransportError::TargetRejected(msg)) => {
                if !dynamic_groups.is_empty() {
                    snapshot.rules.groups.on_dial_success(dynamic_groups);
                }
                Err(io::Error::other(format!("target rejected: {msg}")))
            }
            Err(err) => {
                let msg = err.to_string();
                if !dynamic_groups.is_empty() {
                    snapshot.rules.groups.on_dial_failed(
                        dynamic_groups,
                        &msg,
                        std::time::Instant::now(),
                    );
                }
                Err(io::Error::other(msg))
            }
        }
    }

    /// Opens the DNS upstream connection. DNS is deliberately not matched against the rule
    /// table: the selected mode picks its path, which keeps resolution from recursing.
    pub async fn connect_dns(&self, target: &Target) -> io::Result<Flow> {
        let snapshot = self.snapshot.load_full();
        let (dns_route, dns_locked) = snapshot.dns_route_with_lock();
        match dns_route {
            DnsRoute::Direct => {
                direct_connect(target, snapshot.protector.as_deref(), snapshot.dns_upstream).await
            }
            DnsRoute::Reject => Err(io::Error::other("DNS upstream rejected by policy")),
            DnsRoute::Endpoint(id) => {
                let pool = snapshot
                    .pool_for(&id)
                    .ok_or_else(|| io::Error::other("no endpoint configured for DNS upstream"))?;
                if snapshot.mode == RoutingMode::Rule && snapshot.pools.len() > 1 && !dns_locked {
                    let primary_err =
                        match tokio::time::timeout(RULE_DNS_PRIMARY_TIMEOUT, pool.connect(target))
                            .await
                        {
                            Ok(Ok(flow)) => return Ok(flow),
                            Ok(Err(error)) => error.to_string(),
                            Err(_) => format!("DNS upstream {id} timed out"),
                        };
                    if let Some(backup_id) = snapshot
                        .rules
                        .groups
                        .backup_rule_dns_endpoint(&snapshot.pools, &id)
                        && let Some(backup_pool) = snapshot.pool_for(&backup_id)
                    {
                        let primary_label = snapshot.endpoint_label(&id);
                        let backup_label = snapshot.endpoint_label(&backup_id);
                        crate::client_log::warn_throttled(
                            &format!("dns_fallback:{id}"),
                            std::time::Duration::from_secs(10),
                            format!(
                                "dns primary {primary_label} failed ({primary_err}); \
                                 falling back to {backup_label}"
                            ),
                        );
                        return backup_pool
                            .connect(target)
                            .await
                            .map_err(|error| io::Error::other(error.to_string()));
                    }
                    Err(io::Error::other(primary_err))
                } else {
                    pool.connect(target)
                        .await
                        .map_err(|error| io::Error::other(error.to_string()))
                }
            }
        }
    }

    /// Connects one DNS server through the egress selected by its config fragment
    /// (`DIRECT`, `#RULES`, or a named proxy/group).
    pub(crate) async fn connect_dns_egress(
        &self,
        target: &Target,
        egress: &crate::dns_plan::DnsEgress,
    ) -> io::Result<Flow> {
        use crate::dns_plan::DnsEgress;
        let snapshot = self.snapshot.load_full();
        match egress {
            DnsEgress::Direct => {
                direct_connect(
                    target,
                    snapshot.protector.as_deref(),
                    snapshot.direct_dns_upstream,
                )
                .await
            }
            DnsEgress::Rules => self.connect_dns(target).await,
            DnsEgress::Proxy(name) => {
                let resolved = if snapshot.pools.contains_key(name) {
                    ResolvedTarget::Endpoint(name.clone())
                } else {
                    snapshot
                        .rules
                        .resolve_readonly(&PolicyTarget::Group(name.clone()))
                };
                match resolved {
                    ResolvedTarget::Direct => {
                        direct_connect(
                            target,
                            snapshot.protector.as_deref(),
                            snapshot.direct_dns_upstream,
                        )
                        .await
                    }
                    ResolvedTarget::Endpoint(id) => connect_pool(&snapshot, &id, target)
                        .await
                        .map_err(|error| io::Error::other(error.to_string())),
                    ResolvedTarget::Proxy => {
                        let id = snapshot.selected_endpoint.as_deref().ok_or_else(|| {
                            io::Error::other("no endpoint configured for DNS upstream")
                        })?;
                        connect_pool(&snapshot, id, target)
                            .await
                            .map_err(|error| io::Error::other(error.to_string()))
                    }
                    ResolvedTarget::Reject => {
                        Err(io::Error::other("DNS upstream rejected by policy"))
                    }
                }
            }
        }
    }
}

async fn connect_pool(
    snapshot: &RoutingSnapshot,
    id: &str,
    target: &Target,
) -> Result<Flow, xp_transport::TransportError> {
    let pool = snapshot.pool_for(id).ok_or_else(|| {
        xp_transport::TransportError::Connect(format!("endpoint {id} has no transport pool"))
    })?;
    pool.connect(target).await
}

pub(crate) async fn direct_connect(
    target: &Target,
    protector: Option<&dyn SocketProtector>,
    dns_upstream: SocketAddr,
) -> io::Result<Flow> {
    direct_connect_with_fallback(target, None, protector, dns_upstream).await
}

/// Dials a literal IP directly without `SocketProtector` (`IP_BOUND_IF` / `IPV6_BOUND_IF`).
///
/// Used exclusively for Virtual LAN priority CIDRs (active mounts and local-overlap-suspended
/// CIDRs) so the kernel routes them into the owning `utunN` or directly onto the local LAN
/// with zero DNS lookups.
pub(crate) async fn direct_connect_ip_unprotected(address: SocketAddr) -> io::Result<Flow> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    match tokio::time::timeout(DIRECT_DIAL_TIMEOUT, socket.connect(address)).await {
        Ok(Ok(stream)) => Ok(Box::new(stream)),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "vlan direct dial timed out",
        )),
    }
}

pub(crate) async fn direct_connect_with_fallback(
    target: &Target,
    fallback_ip: Option<IpAddr>,
    protector: Option<&dyn SocketProtector>,
    dns_upstream: SocketAddr,
) -> io::Result<Flow> {
    let host = target
        .host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(&target.host);
    let addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, target.port)],
        Err(_) => {
            let resolved = if protector.is_some() {
                crate::dns::resolve_host_protected(host, dns_upstream, protector)
                    .await
                    .map(|ips| {
                        ips.into_iter()
                            .map(|ip| SocketAddr::new(ip, target.port))
                            .collect::<Vec<_>>()
                    })
            } else {
                tokio::net::lookup_host((host, target.port))
                    .await
                    .map(|iter| iter.collect::<Vec<_>>())
            };
            match resolved {
                Ok(list) if !list.is_empty() => list,
                Ok(_) | Err(_) if fallback_ip.is_some() => {
                    vec![SocketAddr::new(fallback_ip.unwrap(), target.port)]
                }
                Ok(_) => Vec::new(),
                Err(err) => return Err(err),
            }
        }
    };
    direct_connect_addresses(&addresses, host, protector).await
}

pub(crate) async fn direct_connect_addresses(
    addresses: &[SocketAddr],
    host: &str,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<Flow> {
    direct_connect_addresses_with_timeout(addresses, host, protector, DIRECT_DIAL_TIMEOUT, None)
        .await
}

pub(crate) async fn direct_connect_addresses_with_timeout(
    addresses: &[SocketAddr],
    host: &str,
    protector: Option<&dyn SocketProtector>,
    per_addr_timeout: std::time::Duration,
    total_budget: Option<std::time::Duration>,
) -> io::Result<Flow> {
    if addresses.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no address for {host}"),
        ));
    }
    let deadline = total_budget.map(|budget| std::time::Instant::now() + budget);
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, format!("no address for {host}"));
    for &address in addresses {
        let attempt_timeout = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(if last_error.kind() == io::ErrorKind::NotFound {
                        io::Error::new(io::ErrorKind::TimedOut, "direct dial timed out")
                    } else {
                        last_error
                    });
                }
                per_addr_timeout.min(remaining)
            }
            None => per_addr_timeout,
        };
        let socket = match match address {
            SocketAddr::V4(_) => TcpSocket::new_v4(),
            SocketAddr::V6(_) => TcpSocket::new_v6(),
        } {
            Ok(socket) => socket,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        if let Some(protector) = protector {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                protector.protect_fd(socket.as_raw_fd(), address.is_ipv6())?;
            }
            #[cfg(not(unix))]
            protector.protect_none()?;
        }
        match tokio::time::timeout(attempt_timeout, socket.connect(address)).await {
            Ok(Ok(stream)) => return Ok(Box::new(stream)),
            Ok(Err(error)) => last_error = error,
            Err(_) => {
                last_error = io::Error::new(io::ErrorKind::TimedOut, "direct dial timed out");
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn flow_limiter_token_bucket_reports_suppressed() {
        let start = Instant::now();
        let mut limiter = FlowDecisionLimiter::new(start);
        for _ in 0..20 {
            assert_eq!(limiter.check_at(start), Some(0));
        }
        assert_eq!(limiter.check_at(start), None);
        assert_eq!(limiter.check_at(start), None);
        assert_eq!(limiter.check_at(start + Duration::from_secs(1)), Some(2));
    }
}
