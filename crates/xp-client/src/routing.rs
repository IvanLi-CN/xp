//! Routing modes and the ordered Mihomo-style rule policy.
//!
//! Rules are stored as raw lines in the configuration document and compiled here. Local rules
//! are strict: a line the client cannot honour refuses the document. Subscription rules are
//! lenient: unsupported entries are reported as diagnostics and skipped, so one rule a client
//! does not implement cannot take a working subscription down with it.

use crate::policy_groups::{CompiledGroups, PolicyContext, ProxyGroup};
use anyhow::{Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::Arc;

#[path = "routing_sets.rs"]
mod routing_sets;

use routing_sets::{CompileContext, CompiledRuleSet, GeoIpTable, compile_geoip, compile_rule_sets};

/// Bounds on the compiled policy. A router configuration is not a rule database.
pub const MAX_RULES: usize = 4096;
pub const MAX_RULE_LINE_BYTES: usize = 512;
/// Bounds on provider payloads carried in `config.json`. The real Mihomo feed ships
/// roughly nine thousand provider entries; keeping them as sets avoids counting each
/// entry against the operator rule budget while still bounding memory.
pub const MAX_RULE_SET_ENTRIES: usize = 16_384;
/// Upper bound on merged GeoIP ranges retained per configuration. Real country tables are
/// merged from hundreds of thousands of mmdb leaves before they reach this limit.
pub const MAX_GEOIP_ENTRIES: usize = 524_288;
/// Raw CIDR lines accepted while expanding a GeoIP database, before merging adjacent ranges.
pub const MAX_GEOIP_RAW_ENTRIES: usize = 2_000_000;
/// Nesting bound for `AND`/`OR`/`NOT` payloads.
pub const MAX_LOGIC_DEPTH: usize = 16;
/// Diagnostics are surfaced in status responses; keep a hostile feed from growing them without
/// bound.
const MAX_DIAGNOSTICS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    /// Every non-DNS flow uses the selected endpoint (the pre-routing behaviour).
    #[default]
    Global,
    /// First matching rule decides; an unmatched flow falls back to direct.
    Rule,
    /// Every non-DNS flow connects directly through the WAN.
    Direct,
}

/// The routing block of `config.json`.
#[derive(Debug, Clone, Hash, Serialize, Deserialize, Default)]
pub struct RoutingConfig {
    #[serde(default)]
    pub mode: RoutingMode,
    /// Operator-authored rules. These win over subscription rules and are validated strictly.
    #[serde(default)]
    pub rules: Vec<String>,
    /// Rules carried by the current Mihomo/feed body. A failed refresh keeps the previous
    /// list; unsupported lines are reported in diagnostics instead of failing the feed.
    #[serde(default)]
    pub subscription_rules: Vec<String>,
    /// Mihomo-style policy groups. Rules name these groups; `GLOBAL` is built in.
    #[serde(default)]
    pub proxy_groups: Vec<ProxyGroup>,
    /// Manual selections for `select` groups (including `GLOBAL`).
    #[serde(default)]
    pub group_selections: BTreeMap<String, String>,
    /// Manual locks pinning dynamic groups (`fallback`, `url-test`, `load-balance`) to a
    /// specific member while keeping health probing and selection running in dry-run mode.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_locks: BTreeMap<String, String>,
    /// Fetched rule-provider payloads referenced by `RULE-SET` rules.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rule_providers: BTreeMap<String, RuleProvider>,
    /// Expanded GeoIP country ranges referenced by `GEOIP` rules, keyed by lowercase country code.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub geoip: BTreeMap<String, Vec<String>>,
    /// Named sub-rule lists carried by the feed. They are kept for inspection; inbound
    /// listeners that select them are outside the client data plane.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sub_rules: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Hash, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuleProvider {
    #[serde(default)]
    pub behavior: RuleProviderBehavior,
    #[serde(default)]
    pub payload: Vec<String>,
}

#[derive(Debug, Clone, Copy, Hash, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuleProviderBehavior {
    #[default]
    Classical,
    Ipcidr,
    Domain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyTarget {
    Direct,
    Proxy,
    Reject,
    Group(String),
    Endpoint(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    Direct,
    Proxy,
    Reject,
    Endpoint(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDiagnostic {
    pub source: String,
    pub line: usize,
    pub reason: String,
}

/// The destination facts available before the first payload is sent.
#[derive(Debug, Clone, Copy)]
pub struct FlowContext<'a> {
    pub dest: Option<IpAddr>,
    pub port: u16,
    /// Pre-sniff destination hostname recovered from DNS mapping or proxy metadata.
    pub domain: Option<&'a str>,
    /// Hostname discovered by protocol sniffing; rules prefer it over `domain`.
    pub sniff_host: Option<&'a str>,
    pub src: Option<IpAddr>,
    pub src_port: Option<u16>,
    pub network: &'a str,
    pub inbound: &'a str,
    /// Local process identity, when the kernel can attribute one. Router-forwarded TUN
    /// packets carry none; `PROCESS-NAME` rules simply do not match those flows.
    pub process: Option<&'a str>,
}

impl<'a> FlowContext<'a> {
    pub fn rule_host(&self) -> Option<&'a str> {
        self.sniff_host.or(self.domain)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompiledRouting {
    rules: Vec<CompiledRule>,
    pub diagnostics: Vec<RuleDiagnostic>,
    pub local_count: usize,
    pub subscription_count: usize,
    pub groups: CompiledGroups,
}

impl RoutingConfig {
    /// Compiles the policy. Local errors are fatal; subscription errors become diagnostics.
    pub fn compile(&self) -> Result<CompiledRouting> {
        self.compile_with_limit(MAX_RULES)
    }

    /// Compiles under a profile rule ceiling. Local overflow is an error; subscription
    /// overflow stops at the ceiling and becomes a diagnostic, like any other skipped line.
    pub fn compile_with_limit(&self, limit: usize) -> Result<CompiledRouting> {
        self.compile_with_context(
            limit,
            PolicyContext {
                endpoints: &[],
                selected_endpoint: None,
                legacy_server: false,
            },
        )
    }

    /// Compiles under a profile rule ceiling with the endpoint and group context a running
    /// client has. Local overflow is an error; subscription overflow stops at the ceiling and
    /// becomes a diagnostic, like any other skipped line.
    pub fn compile_with_context(
        &self,
        limit: usize,
        context: PolicyContext<'_>,
    ) -> Result<CompiledRouting> {
        let limit = limit.min(MAX_RULES);
        let groups = CompiledGroups::compile_with_locks(
            &self.proxy_groups,
            &self.group_selections,
            &self.group_locks,
            context,
        )?;
        let geoip = compile_geoip(&self.geoip)?;
        let mut diagnostics = Vec::new();
        let rule_sets = compile_rule_sets(&self.rule_providers, &geoip, &mut diagnostics)?;
        let compile_context = CompileContext {
            rule_sets: &rule_sets,
            geoip: &geoip,
        };
        let mut seen_match = false;
        let (local, _) = compile_list(
            &self.rules,
            true,
            "local",
            limit,
            &mut seen_match,
            &groups,
            &compile_context,
        )?;
        let remaining = limit.saturating_sub(local.len());
        let (subscription, subscription_diagnostics) = compile_list(
            &self.subscription_rules,
            false,
            "subscription",
            remaining,
            &mut seen_match,
            &groups,
            &compile_context,
        )?;
        for diagnostic in subscription_diagnostics {
            if diagnostics.len() < MAX_DIAGNOSTICS {
                diagnostics.push(diagnostic);
            }
        }
        let local_count = local.len();
        let subscription_count = subscription.len();
        let mut rules = local;
        rules.extend(subscription);
        Ok(CompiledRouting {
            rules,
            diagnostics,
            local_count,
            subscription_count,
            groups,
        })
    }
}

impl CompiledRouting {
    /// Resolves the `MATCH` rule target to a live endpoint id, when present.
    pub fn default_match_endpoint<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
    ) -> Option<String> {
        match self.default_match_dns_choice(pools) {
            Some(crate::policy_groups::RuleDnsChoice::Endpoint { id, .. }) => Some(id),
            _ => None,
        }
    }

    /// Resolves the `MATCH` rule target for DNS in a single lock-aware pass.
    pub(crate) fn default_match_dns_choice<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
    ) -> Option<crate::policy_groups::RuleDnsChoice> {
        let rule = self
            .rules
            .iter()
            .find(|rule| matches!(rule.matcher, Matcher::Match))?;
        let (resolved, locked) = self.groups.resolve_target_readonly_with_lock(&rule.target);
        match resolved {
            ResolvedTarget::Endpoint(id) if pools.contains_key(&id) => {
                Some(crate::policy_groups::RuleDnsChoice::Endpoint { id, locked })
            }
            ResolvedTarget::Endpoint(_) | ResolvedTarget::Reject if locked => {
                Some(crate::policy_groups::RuleDnsChoice::Reject)
            }
            _ => None,
        }
    }

    pub fn decide(&self, mode: RoutingMode, context: &FlowContext<'_>) -> PolicyTarget {
        match mode {
            RoutingMode::Direct => PolicyTarget::Direct,
            RoutingMode::Global => PolicyTarget::Group("GLOBAL".to_owned()),
            RoutingMode::Rule => {
                let domain = context
                    .rule_host()
                    .map(|domain| domain.trim_end_matches('.').to_ascii_lowercase());
                for rule in &self.rules {
                    if rule.matches(context, domain.as_deref()) {
                        return rule.target.clone();
                    }
                }
                // The recommendation approved for v1: an unmatched rule-mode flow is direct.
                PolicyTarget::Direct
            }
        }
    }

    /// Evaluates rules lazily resolving `dest` via `resolve` only on a non-`no-resolve` IP/GEOIP
    /// rule when `context.dest` is absent and `context.domain` is present (ADR 0057).
    pub async fn decide_async<F, Fut>(
        &self,
        mode: RoutingMode,
        context: FlowContext<'_>,
        mut resolve: F,
    ) -> (PolicyTarget, Option<IpAddr>)
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Option<IpAddr>>,
    {
        match mode {
            RoutingMode::Direct => (PolicyTarget::Direct, context.dest),
            RoutingMode::Global => (PolicyTarget::Group("GLOBAL".to_owned()), context.dest),
            RoutingMode::Rule => {
                let domain = context
                    .rule_host()
                    .map(|domain| domain.trim_end_matches('.').to_ascii_lowercase());
                let host = context
                    .domain
                    .map(|host| host.trim_end_matches('.').to_ascii_lowercase());
                let mut ctx = context;
                let mut attempted = false;
                for rule in &self.rules {
                    if ctx.dest.is_none()
                        && !attempted
                        && let Some(host) = host.as_deref()
                        && rule.matcher.needs_dest_resolve(&ctx, domain.as_deref())
                    {
                        attempted = true;
                        ctx.dest = resolve(host.to_owned()).await;
                    }
                    if rule.matches(&ctx, domain.as_deref()) {
                        return (rule.target.clone(), ctx.dest);
                    }
                }
                (PolicyTarget::Direct, ctx.dest)
            }
        }
    }

    pub fn resolve(&self, target: &PolicyTarget) -> ResolvedTarget {
        self.groups.resolve_target(target)
    }

    /// Returns the first matching rule's source metadata for flow diagnostics.
    pub fn matched_rule(
        &self,
        mode: RoutingMode,
        context: &FlowContext<'_>,
    ) -> Option<MatchedRule> {
        if mode != RoutingMode::Rule {
            return None;
        }
        let domain = context
            .rule_host()
            .map(|domain| domain.trim_end_matches('.').to_ascii_lowercase());
        self.rules
            .iter()
            .find(|rule| rule.matches(context, domain.as_deref()))
            .map(|rule| MatchedRule {
                source: rule.source.clone(),
                line: rule.line,
                raw: rule.raw.clone(),
            })
    }

    pub fn resolve_with_chain(&self, target: &PolicyTarget) -> crate::policy_groups::RouteDecision {
        self.groups.resolve_target_with_chain(target)
    }

    pub fn resolve_readonly(&self, target: &PolicyTarget) -> ResolvedTarget {
        self.groups.resolve_target_readonly(target)
    }

    pub fn resolve_dry_run_readonly(&self, target: &PolicyTarget) -> ResolvedTarget {
        self.groups.resolve_target_dry_run_readonly(target)
    }

    pub fn needed_endpoints(&self, mode: RoutingMode) -> BTreeSet<String> {
        let mut endpoints = BTreeSet::new();
        match mode {
            RoutingMode::Global => {
                self.groups
                    .collect_dialed(&PolicyTarget::Group("GLOBAL".to_owned()), &mut endpoints);
            }
            RoutingMode::Rule => {
                for rule in &self.rules {
                    self.groups.collect_dialed(&rule.target, &mut endpoints);
                }
            }
            RoutingMode::Direct => {}
        }
        endpoints
    }

    /// Endpoints whose resolution failure must fail snapshot construction: explicit endpoint
    /// targets. Members reached through a policy group may be skipped because groups fall back.
    pub fn required_endpoints(&self, mode: RoutingMode) -> BTreeSet<String> {
        let mut endpoints = BTreeSet::new();
        match mode {
            RoutingMode::Global => {
                self.groups
                    .collect_required(&PolicyTarget::Group("GLOBAL".to_owned()), &mut endpoints);
            }
            RoutingMode::Rule => {
                for rule in &self.rules {
                    self.groups.collect_required(&rule.target, &mut endpoints);
                }
            }
            RoutingMode::Direct => {}
        }
        endpoints
    }

    /// Whether this policy can ever select the selected endpoint. Direct-only rule sets do not
    /// need an endpoint, which is what lets `direct` and direct-only `rule` run without a feed.
    pub fn requires_proxy(&self, mode: RoutingMode) -> bool {
        match mode {
            RoutingMode::Global => self
                .groups
                .requires_proxy(&PolicyTarget::Group("GLOBAL".to_owned())),
            RoutingMode::Direct => false,
            RoutingMode::Rule => self
                .rules
                .iter()
                .any(|rule| self.groups.requires_proxy(&rule.target)),
        }
    }
}

#[derive(Debug, Clone)]
struct CompiledRule {
    matcher: Matcher,
    target: PolicyTarget,
    source: String,
    line: usize,
    raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedRule {
    pub source: String,
    pub line: usize,
    pub raw: String,
}

#[derive(Debug, Clone)]
enum Matcher {
    Domain(String),
    DomainSuffix(String),
    DomainSuffixOnly(String),
    DomainKeyword(String),
    DomainRegex(Regex),
    DomainWildcard(String),
    Ip {
        net: IpNet,
        source: bool,
        no_resolve: bool,
    },
    IpSuffix {
        suffix: IpSuffix,
        source: bool,
        no_resolve: bool,
    },
    Port {
        ranges: PortRanges,
        source: bool,
    },
    Network(String),
    Inbound(String),
    ProcessName(String),
    GeoIp {
        table: Arc<GeoIpTable>,
        source: bool,
        no_resolve: bool,
    },
    RuleSet {
        set: Arc<CompiledRuleSet>,
        source: bool,
        no_resolve: bool,
    },
    Logic(LogicOp, Vec<Matcher>),
    Match,
}

impl CompiledRule {
    fn matches(&self, context: &FlowContext<'_>, domain: Option<&str>) -> bool {
        self.matcher.matches(context, domain)
    }
}

impl Matcher {
    pub(super) fn has_resolvable_dest(&self) -> bool {
        match self {
            Matcher::Ip {
                source: false,
                no_resolve: false,
                ..
            }
            | Matcher::IpSuffix {
                source: false,
                no_resolve: false,
                ..
            }
            | Matcher::GeoIp {
                source: false,
                no_resolve: false,
                ..
            } => true,
            Matcher::RuleSet {
                set,
                source: false,
                no_resolve: false,
            } => set.has_resolvable_dest(),
            Matcher::Logic(_, rules) => rules.iter().any(Matcher::has_resolvable_dest),
            _ => false,
        }
    }

    pub(super) fn needs_dest_resolve(
        &self,
        context: &FlowContext<'_>,
        domain: Option<&str>,
    ) -> bool {
        if context.dest.is_some() || domain.is_none() {
            return false;
        }
        match self {
            Matcher::Ip {
                source: false,
                no_resolve: false,
                ..
            }
            | Matcher::IpSuffix {
                source: false,
                no_resolve: false,
                ..
            }
            | Matcher::GeoIp {
                source: false,
                no_resolve: false,
                ..
            } => true,
            Matcher::RuleSet {
                set,
                source: false,
                no_resolve: false,
            } => !set.matches_without_dest(context, domain) && set.has_resolvable_dest(),
            Matcher::Logic(op, rules) => match op {
                LogicOp::And => {
                    let definite_false = rules.iter().any(|r| {
                        !r.needs_dest_resolve(context, domain) && !r.matches(context, domain)
                    });
                    !definite_false && rules.iter().any(|r| r.needs_dest_resolve(context, domain))
                }
                LogicOp::Or => {
                    let definite_true = rules.iter().any(|r| {
                        !r.needs_dest_resolve(context, domain) && r.matches(context, domain)
                    });
                    !definite_true && rules.iter().any(|r| r.needs_dest_resolve(context, domain))
                }
                LogicOp::Not => rules
                    .first()
                    .is_some_and(|r| r.needs_dest_resolve(context, domain)),
            },
            _ => false,
        }
    }

    fn matches(&self, context: &FlowContext<'_>, domain: Option<&str>) -> bool {
        match self {
            Matcher::Match => true,
            Matcher::Domain(expected) => domain == Some(expected.as_str()),
            Matcher::DomainSuffix(suffix) => domain.is_some_and(|name| {
                name == suffix
                    || (name.len() > suffix.len()
                        && name.ends_with(suffix.as_str())
                        && name.as_bytes()[name.len() - suffix.len() - 1] == b'.')
            }),
            Matcher::DomainSuffixOnly(suffix) => domain.is_some_and(|name| {
                name.len() > suffix.len()
                    && name.ends_with(suffix.as_str())
                    && name.as_bytes()[name.len() - suffix.len() - 1] == b'.'
            }),
            Matcher::DomainKeyword(keyword) => domain.is_some_and(|name| name.contains(keyword)),
            Matcher::DomainRegex(regex) => domain.is_some_and(|name| regex.is_match(name)),
            Matcher::DomainWildcard(pattern) => {
                domain.is_some_and(|name| wildcard_matches(pattern, name))
            }
            Matcher::Ip { net, source, .. } => {
                let address = if *source { context.src } else { context.dest };
                address.is_some_and(|address| net.contains(address))
            }
            Matcher::IpSuffix { suffix, source, .. } => {
                let address = if *source { context.src } else { context.dest };
                address.is_some_and(|address| suffix.matches(address))
            }
            Matcher::Port { ranges, source } => {
                let port = if *source {
                    context.src_port
                } else {
                    Some(context.port)
                };
                port.is_some_and(|port| ranges.contains(port))
            }
            Matcher::Network(expected) => context.network.eq_ignore_ascii_case(expected),
            Matcher::Inbound(expected) => context.inbound.eq_ignore_ascii_case(expected),
            Matcher::ProcessName(expected) => context
                .process
                .is_some_and(|name| name.eq_ignore_ascii_case(expected)),
            Matcher::GeoIp { table, source, .. } => {
                let address = if *source { context.src } else { context.dest };
                address.is_some_and(|address| table.contains(address))
            }
            Matcher::RuleSet { set, source, .. } => {
                if *source {
                    let swapped = FlowContext {
                        dest: context.src,
                        port: context.src_port.unwrap_or(0),
                        domain: None,
                        sniff_host: None,
                        src: context.src,
                        src_port: context.src_port,
                        network: context.network,
                        inbound: context.inbound,
                        process: context.process,
                    };
                    set.matches(&swapped, None)
                } else {
                    set.matches(context, domain)
                }
            }
            Matcher::Logic(op, rules) => match op {
                LogicOp::And => rules.iter().all(|rule| rule.matches(context, domain)),
                LogicOp::Or => rules.iter().any(|rule| rule.matches(context, domain)),
                LogicOp::Not => rules
                    .first()
                    .is_some_and(|rule| !rule.matches(context, domain)),
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum IpNet {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl IpNet {
    fn contains(&self, address: IpAddr) -> bool {
        match (self, address) {
            (IpNet::V4 { network, prefix }, IpAddr::V4(address)) => {
                let mask = mask_v4(*prefix);
                u32::from(address) & mask == *network
            }
            (IpNet::V6 { network, prefix }, IpAddr::V6(address)) => {
                let mask = mask_v6(*prefix);
                u128::from(address) & mask == *network
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum IpSuffix {
    V4 { address: u32, bits: u8 },
    V6 { address: u128, bits: u8 },
}

impl IpSuffix {
    fn matches(&self, address: IpAddr) -> bool {
        match (self, address) {
            (IpSuffix::V4 { address, bits }, IpAddr::V4(candidate)) => {
                let mask = if *bits == 0 {
                    0
                } else {
                    u32::MAX >> (32 - u32::from(*bits))
                };
                u32::from(candidate) & mask == *address & mask
            }
            (IpSuffix::V6 { address, bits }, IpAddr::V6(candidate)) => {
                let mask = if *bits == 0 {
                    0
                } else {
                    u128::MAX >> (128 - u128::from(*bits))
                };
                u128::from(candidate) & mask == *address & mask
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum LogicOp {
    And,
    Or,
    Not,
}

#[path = "routing_parse.rs"]
mod routing_parse;
use routing_parse::{PortRanges, mask_v4, mask_v6, parse_rule, wildcard_matches};

fn compile_list(
    lines: &[String],
    strict: bool,
    source: &str,
    limit: usize,
    seen_match: &mut bool,
    groups: &CompiledGroups,
    context: &CompileContext<'_>,
) -> Result<(Vec<CompiledRule>, Vec<RuleDiagnostic>)> {
    let mut rules = Vec::new();
    let mut diagnostics = Vec::new();
    for (index, raw) in lines.iter().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // A MATCH in an earlier list already covers every destination; later rules from the
        // next source can never be reached and must not affect `requires_proxy`.
        if *seen_match {
            let reason = "rule after MATCH".to_string();
            if strict {
                bail!("{source} rule line {line_number}: {reason}");
            }
            push_diagnostic(&mut diagnostics, source, line_number, reason);
            continue;
        }
        if rules.len() >= limit {
            let reason = format!("rule limit {limit} reached");
            if strict {
                bail!("{source} rule line {line_number}: {reason}");
            }
            push_diagnostic(&mut diagnostics, source, line_number, reason);
            break;
        }
        if line.len() > MAX_RULE_LINE_BYTES {
            let reason = format!("rule line exceeds {MAX_RULE_LINE_BYTES} bytes");
            if strict {
                bail!("{source} rule line {line_number}: {reason}");
            }
            push_diagnostic(&mut diagnostics, source, line_number, reason);
            continue;
        }
        match parse_rule(line, strict, groups, context) {
            Ok((mut rule, normalized)) => {
                if let Some(target) = normalized {
                    push_diagnostic(
                        &mut diagnostics,
                        source,
                        line_number,
                        format!("target '{target}' mapped to PROXY"),
                    );
                }
                if matches!(rule.matcher, Matcher::Match) {
                    *seen_match = true;
                }
                rule.source = source.to_owned();
                rule.line = line_number;
                rule.raw = line.to_owned();
                rules.push(rule);
            }
            Err(reason) => {
                if strict {
                    bail!("{source} rule line {line_number}: {reason}");
                }
                push_diagnostic(&mut diagnostics, source, line_number, reason);
            }
        }
    }
    Ok((rules, diagnostics))
}

/// Whether any local rule targets `group`. Empty groups referenced by local rules are
/// retained as a fail-closed `REJECT` group instead of making the document invalid.
pub(crate) fn local_rules_reference_group(rules: &[String], group: &str) -> bool {
    rules.iter().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        let fields = routing_parse::split_rule_fields(line, true);
        let target = if fields
            .first()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("MATCH"))
        {
            fields.get(1)
        } else {
            fields.get(2)
        };
        target.is_some_and(|target| target.trim() == group)
    })
}

pub(super) fn push_diagnostic(
    diagnostics: &mut Vec<RuleDiagnostic>,
    source: &str,
    line: usize,
    reason: String,
) {
    if diagnostics.len() < MAX_DIAGNOSTICS {
        diagnostics.push(RuleDiagnostic {
            source: source.to_owned(),
            line,
            reason,
        });
    }
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "routing_group_tests.rs"]
mod group_tests;

#[cfg(test)]
#[path = "routing_rule_tests.rs"]
mod rule_tests;
