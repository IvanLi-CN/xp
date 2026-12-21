//! Routing modes and the ordered Mihomo-style rule policy.
//!
//! Rules are stored as raw lines in the configuration document and compiled here. Local rules
//! are strict: a line the client cannot honour refuses the document. Subscription rules are
//! lenient: unsupported entries are reported as diagnostics and skipped, so one rule a client
//! does not implement cannot take a working subscription down with it.

use crate::policy_groups::{CompiledGroups, PolicyContext, ProxyGroup};
use anyhow::{Result, bail};
use regex::{Regex, RegexBuilder};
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
pub const MAX_GEOIP_ENTRIES: usize = 16_384;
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
    pub domain: Option<&'a str>,
    pub src: Option<IpAddr>,
    pub src_port: Option<u16>,
    pub network: &'a str,
    pub inbound: &'a str,
    /// Local process identity, when the kernel can attribute one. Router-forwarded TUN
    /// packets carry none; `PROCESS-NAME` rules simply do not match those flows.
    pub process: Option<&'a str>,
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
        let groups = CompiledGroups::compile(&self.proxy_groups, &self.group_selections, context)?;
        let geoip = compile_geoip(&self.geoip)?;
        let rule_sets = compile_rule_sets(&self.rule_providers, &geoip)?;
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
        let (subscription, diagnostics) = compile_list(
            &self.subscription_rules,
            false,
            "subscription",
            remaining,
            &mut seen_match,
            &groups,
            &compile_context,
        )?;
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
    pub fn decide(&self, mode: RoutingMode, context: &FlowContext<'_>) -> PolicyTarget {
        match mode {
            RoutingMode::Direct => PolicyTarget::Direct,
            RoutingMode::Global => PolicyTarget::Group("GLOBAL".to_owned()),
            RoutingMode::Rule => {
                let domain = context
                    .domain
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

    pub fn resolve(&self, target: &PolicyTarget) -> ResolvedTarget {
        self.groups.resolve_target(target)
    }

    pub fn needed_endpoints(&self, mode: RoutingMode) -> BTreeSet<String> {
        let mut endpoints = BTreeSet::new();
        match mode {
            RoutingMode::Global => {
                self.groups
                    .collect_endpoints(&PolicyTarget::Group("GLOBAL".to_owned()), &mut endpoints);
            }
            RoutingMode::Rule => {
                for rule in &self.rules {
                    self.groups.collect_endpoints(&rule.target, &mut endpoints);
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
}

#[derive(Debug, Clone)]
enum Matcher {
    Domain(String),
    DomainSuffix(String),
    DomainKeyword(String),
    DomainRegex(Regex),
    DomainWildcard(String),
    Ip {
        net: IpNet,
        source: bool,
    },
    IpSuffix {
        net: IpNet,
        source: bool,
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
    },
    RuleSet(Arc<CompiledRuleSet>),
    Logic(LogicOp, Vec<Matcher>),
    Match,
}

impl CompiledRule {
    fn matches(&self, context: &FlowContext<'_>, domain: Option<&str>) -> bool {
        self.matcher.matches(context, domain)
    }
}

impl Matcher {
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
            Matcher::DomainKeyword(keyword) => domain.is_some_and(|name| name.contains(keyword)),
            Matcher::DomainRegex(regex) => domain.is_some_and(|name| regex.is_match(name)),
            Matcher::DomainWildcard(pattern) => {
                domain.is_some_and(|name| wildcard_matches(pattern, name))
            }
            Matcher::Ip { net, source } => {
                let address = if *source { context.src } else { context.dest };
                address.is_some_and(|address| net.contains(address))
            }
            Matcher::IpSuffix { net, source } => {
                let address = if *source { context.src } else { context.dest };
                address.is_some_and(|address| net.contains_suffix(address))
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
            Matcher::GeoIp { table, source } => {
                let address = if *source { context.src } else { context.dest };
                address.is_some_and(|address| table.contains(address))
            }
            Matcher::RuleSet(rule_set) => rule_set.matches(context, domain),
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

impl IpNet {
    fn contains_suffix(&self, address: IpAddr) -> bool {
        match (self, address) {
            (IpNet::V4 { network, prefix }, IpAddr::V4(address)) => {
                let bits = *prefix;
                let mask = if bits == 0 {
                    0
                } else {
                    u32::MAX >> (32 - u32::from(bits))
                };
                u32::from(address) & mask == *network & mask
            }
            (IpNet::V6 { network, prefix }, IpAddr::V6(address)) => {
                let bits = *prefix;
                let mask = if bits == 0 {
                    0
                } else {
                    u128::MAX >> (128 - u128::from(bits))
                };
                u128::from(address) & mask == *network & mask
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

#[derive(Debug, Clone)]
struct PortRanges(Vec<(u16, u16)>);

impl PortRanges {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        let mut ranges = Vec::new();
        for part in raw
            .split(['/', ','])
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            let (start, end) = if let Some((start, end)) = part.split_once('-') {
                (
                    start
                        .parse::<u16>()
                        .map_err(|_| format!("invalid port range '{part}'"))?,
                    end.parse::<u16>()
                        .map_err(|_| format!("invalid port range '{part}'"))?,
                )
            } else {
                let port = part
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port '{part}'"))?;
                (port, port)
            };
            if start == 0 || end == 0 || start > end {
                return Err(format!("invalid port range '{part}'"));
            }
            ranges.push((start, end));
        }
        if ranges.is_empty() {
            return Err("port rule has no ports".into());
        }
        Ok(Self(ranges))
    }

    fn contains(&self, port: u16) -> bool {
        self.0
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&port))
    }
}

fn wildcard_matches(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = p;
            mark = v;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            v = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn mask_v4(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn mask_v6(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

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
            Ok((rule, normalized)) => {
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

fn push_diagnostic(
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

fn parse_rule(
    line: &str,
    strict_target: bool,
    groups: &CompiledGroups,
    context: &CompileContext<'_>,
) -> std::result::Result<(CompiledRule, Option<String>), String> {
    let fields = split_top_level(line);
    let Some(kind) = fields.first() else {
        return Err("empty rule".into());
    };
    let kind = kind.to_ascii_uppercase();
    if kind == "MATCH" {
        if fields.len() != 2 {
            return Err("MATCH takes exactly one target".into());
        }
        let (target, normalized) = parse_target(fields[1], strict_target, groups)?;
        return Ok((
            CompiledRule {
                matcher: Matcher::Match,
                target,
            },
            normalized,
        ));
    }
    if fields.len() < 3 {
        return Err(format!("{kind} needs a payload and a target"));
    }
    let matcher = if matches!(kind.as_str(), "AND" | "OR" | "NOT") {
        parse_logic(&kind, fields[1], context, strict_target)?
    } else {
        parse_matcher(&kind, fields[1], &fields[3..], context, strict_target)?
    };
    let (target, normalized) = parse_target(fields[2], strict_target, groups)?;
    Ok((CompiledRule { matcher, target }, normalized))
}

fn parse_matcher(
    kind: &str,
    payload: &str,
    params: &[&str],
    context: &CompileContext<'_>,
    strict: bool,
) -> std::result::Result<Matcher, String> {
    match kind {
        "DOMAIN" => Ok(Matcher::Domain(normalize_domain(payload)?)),
        "DOMAIN-SUFFIX" => {
            let value = payload.trim();
            if value.contains('*') || value.contains('?') {
                Ok(Matcher::DomainWildcard(normalize_keyword(value)?))
            } else {
                Ok(Matcher::DomainSuffix(normalize_suffix(value)?))
            }
        }
        "DOMAIN-KEYWORD" => Ok(Matcher::DomainKeyword(normalize_keyword(payload)?)),
        "DOMAIN-WILDCARD" => Ok(Matcher::DomainWildcard(normalize_keyword(payload)?)),
        "DOMAIN-REGEX" => {
            let regex = RegexBuilder::new(payload.trim())
                .case_insensitive(true)
                .build()
                .map_err(|error| format!("invalid DOMAIN-REGEX: {error}"))?;
            Ok(Matcher::DomainRegex(regex))
        }
        "IP-CIDR" | "IP-CIDR6" | "SRC-IP-CIDR" | "SRC-IP-CIDR6" => {
            let (source, _) = parse_ip_params(params)?;
            let source = source || kind.starts_with("SRC-");
            let ipv6 = kind.ends_with('6') || (!strict && payload.trim().contains(':'));
            Ok(Matcher::Ip {
                net: parse_ipnet(payload, ipv6)?,
                source,
            })
        }
        "IP-SUFFIX" | "SRC-IP-SUFFIX" => {
            let (source, _) = parse_ip_params(params)?;
            let source = source || kind.starts_with("SRC-");
            Ok(Matcher::IpSuffix {
                net: parse_ipnet(payload, false)?,
                source,
            })
        }
        "DST-PORT" | "SRC-PORT" => {
            if !params.is_empty() {
                return Err(format!("{kind} takes no extra parameters"));
            }
            Ok(Matcher::Port {
                ranges: PortRanges::parse(payload)?,
                source: kind == "SRC-PORT",
            })
        }
        "NETWORK" => {
            let value = payload.trim().to_ascii_lowercase();
            if value != "tcp" && value != "udp" {
                return Err(format!("NETWORK only accepts tcp or udp, got '{payload}'"));
            }
            Ok(Matcher::Network(value))
        }
        "IN-TYPE" => {
            let value = payload.trim();
            if value.is_empty() {
                return Err("IN-TYPE payload is empty".into());
            }
            Ok(Matcher::Inbound(value.to_owned()))
        }
        "PROCESS-NAME" => {
            let value = payload.trim();
            if value.is_empty() {
                return Err("PROCESS-NAME payload is empty".into());
            }
            Ok(Matcher::ProcessName(value.to_ascii_lowercase()))
        }
        "GEOIP" | "SRC-GEOIP" => {
            let (source, _) = parse_ip_params(params)?;
            let source = source || kind == "SRC-GEOIP";
            let country = payload.trim().to_ascii_lowercase();
            if country.is_empty() {
                return Err("GEOIP country is empty".into());
            }
            let Some(table) = context.geoip.get(&country) else {
                return Err(format!("GEOIP country '{country}' has no loaded database"));
            };
            Ok(Matcher::GeoIp {
                table: Arc::clone(table),
                source,
            })
        }
        "RULE-SET" => {
            let name = payload.trim();
            if name.is_empty() {
                return Err("RULE-SET provider name is empty".into());
            }
            let Some(rule_set) = context.rule_sets.get(name) else {
                return Err(format!("unknown rule-provider '{name}'"));
            };
            Ok(Matcher::RuleSet(Arc::clone(rule_set)))
        }
        other => Err(format!("unsupported rule type {other}")),
    }
}

fn parse_ip_params(params: &[&str]) -> std::result::Result<(bool, bool), String> {
    let mut source = false;
    let mut no_resolve = false;
    for param in params {
        let value = param.trim().to_ascii_lowercase();
        match value.as_str() {
            "" => {}
            "src" => source = true,
            "no-resolve" => no_resolve = true,
            other => return Err(format!("unknown IP rule parameter '{other}'")),
        }
    }
    Ok((source, no_resolve))
}

fn parse_logic(
    kind: &str,
    payload: &str,
    context: &CompileContext<'_>,
    strict: bool,
) -> std::result::Result<Matcher, String> {
    let payload = payload.trim();
    let Some(inner) = payload
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
    else {
        return Err(format!("{kind} payload must be wrapped in parentheses"));
    };
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    for (index, ch) in inner.char_indices() {
        match ch {
            '(' => {
                if depth == 0 {
                    start = Some(index + 1);
                }
                depth += 1;
            }
            ')' => {
                if depth == 0 {
                    return Err(format!("{kind} has an unmatched ')'"));
                }
                depth -= 1;
                if depth == 0
                    && let Some(begin) = start.take()
                {
                    parts.push(&inner[begin..index]);
                }
            }
            ',' if depth == 0 => {}
            _ => {}
        }
    }
    if depth != 0 {
        return Err(format!("{kind} has an unmatched '('"));
    }
    if parts.is_empty() {
        return Err(format!("{kind} needs at least one sub-rule"));
    }
    if kind == "NOT" && parts.len() != 1 {
        return Err("NOT takes exactly one sub-rule".into());
    }
    let mut rules = Vec::with_capacity(parts.len());
    for part in parts {
        let fields = split_top_level(part);
        let Some(sub_kind) = fields.first() else {
            return Err(format!("{kind} contains an empty sub-rule"));
        };
        let sub_kind = sub_kind.to_ascii_uppercase();
        if matches!(sub_kind.as_str(), "MATCH" | "SUB-RULE") {
            return Err(format!("{sub_kind} is not allowed inside a logic rule"));
        }
        if fields.len() < 2 {
            return Err(format!("{kind} sub-rule '{part}' has no payload"));
        }
        let matcher = if matches!(sub_kind.as_str(), "AND" | "OR" | "NOT") {
            parse_logic(&sub_kind, fields[1], context, strict)?
        } else {
            parse_matcher(&sub_kind, fields[1], &fields[2..], context, strict)?
        };
        rules.push(matcher);
    }
    let op = match kind {
        "AND" => LogicOp::And,
        "OR" => LogicOp::Or,
        _ => LogicOp::Not,
    };
    Ok(Matcher::Logic(op, rules))
}

fn split_top_level(line: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, ch) in line.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                fields.push(line[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    fields.push(line[start..].trim());
    fields
}

fn parse_target(
    raw: &str,
    strict: bool,
    groups: &CompiledGroups,
) -> std::result::Result<(PolicyTarget, Option<String>), String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("rule target is empty".into());
    }
    if let Some(target) = groups.lookup(value) {
        return Ok((target, None));
    }
    match value.to_ascii_uppercase().as_str() {
        "DIRECT" => Ok((PolicyTarget::Direct, None)),
        "PROXY" => Ok((PolicyTarget::Proxy, None)),
        "REJECT" | "REJECT-DROP" => Ok((PolicyTarget::Reject, None)),
        "PASS" => Err("PASS rule target is not supported".into()),
        // Mihomo subscriptions name proxy groups or proxy nodes. This client has one active
        // endpoint and no groups, so every proxy target maps to it; the diagnostic surface
        // still tells the operator that a target was normalized rather than resolved by name.
        _ if !strict => Ok((PolicyTarget::Proxy, Some(value.to_owned()))),
        _ => Err(format!(
            "unsupported rule target '{value}'; expected DIRECT, PROXY, REJECT, a group or endpoint"
        )),
    }
}

fn normalize_domain(raw: &str) -> std::result::Result<String, String> {
    let value = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if value.is_empty() {
        return Err("domain is empty".into());
    }
    if value.chars().any(char::is_whitespace) {
        return Err("domain contains whitespace".into());
    }
    Ok(value)
}

fn normalize_suffix(raw: &str) -> std::result::Result<String, String> {
    let value = raw.trim().trim_start_matches('.').trim_end_matches('.');
    normalize_domain(value)
}

fn normalize_keyword(raw: &str) -> std::result::Result<String, String> {
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty() {
        return Err("domain keyword is empty".into());
    }
    if value.chars().any(char::is_whitespace) {
        return Err("domain keyword contains whitespace".into());
    }
    Ok(value)
}

fn parse_ipnet(raw: &str, ipv6: bool) -> std::result::Result<IpNet, String> {
    let (address, prefix) = match raw.split_once('/') {
        Some((address, prefix)) => (
            address,
            prefix
                .parse::<u8>()
                .map_err(|_| format!("invalid CIDR prefix in '{raw}'"))?,
        ),
        None => (raw, if ipv6 { 128 } else { 32 }),
    };
    let address: IpAddr = address
        .parse()
        .map_err(|_| format!("invalid CIDR address '{address}'"))?;
    if ipv6 {
        let IpAddr::V6(address) = address else {
            return Err(format!("IP-CIDR6 requires an IPv6 network: '{raw}'"));
        };
        if prefix > 128 {
            return Err(format!("IPv6 prefix {prefix} is outside 0..=128"));
        }
        Ok(IpNet::V6 {
            network: u128::from(address) & mask_v6(prefix),
            prefix,
        })
    } else {
        let IpAddr::V4(address) = address else {
            return Err(format!("IP-CIDR requires an IPv4 network: '{raw}'"));
        };
        if prefix > 32 {
            return Err(format!("IPv4 prefix {prefix} is outside 0..=32"));
        }
        Ok(IpNet::V4 {
            network: u32::from(address) & mask_v4(prefix),
            prefix,
        })
    }
}

fn parse_cidr_any(raw: &str) -> std::result::Result<IpNet, String> {
    let raw = raw.trim();
    let address = raw
        .split_once('/')
        .map(|(address, _)| address)
        .unwrap_or(raw);
    let ipv6 = address.contains(':');
    if raw.contains('/') {
        parse_ipnet(raw, ipv6)
    } else {
        let prefix = if ipv6 { 128 } else { 32 };
        parse_ipnet(&format!("{raw}/{prefix}"), ipv6)
    }
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;
