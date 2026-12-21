//! Routing modes and the ordered Mihomo-style rule policy.
//!
//! Rules are stored as raw lines in the configuration document and compiled here. Local rules
//! are strict: a line the client cannot honour refuses the document. Subscription rules are
//! lenient: unsupported entries are reported as diagnostics and skipped, so one rule a client
//! does not implement cannot take a working subscription down with it.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Bounds on the compiled policy. A router configuration is not a rule database.
pub const MAX_RULES: usize = 4096;
pub const MAX_RULE_LINE_BYTES: usize = 512;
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyTarget {
    Direct,
    Proxy,
    Reject,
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
}

#[derive(Debug, Clone, Default)]
pub struct CompiledRouting {
    rules: Vec<CompiledRule>,
    pub diagnostics: Vec<RuleDiagnostic>,
    pub local_count: usize,
    pub subscription_count: usize,
}

impl RoutingConfig {
    /// Compiles the policy. Local errors are fatal; subscription errors become diagnostics.
    pub fn compile(&self) -> Result<CompiledRouting> {
        self.compile_with_limit(MAX_RULES)
    }

    /// Compiles under a profile rule ceiling. Local overflow is an error; subscription
    /// overflow stops at the ceiling and becomes a diagnostic, like any other skipped line.
    pub fn compile_with_limit(&self, limit: usize) -> Result<CompiledRouting> {
        let limit = limit.min(MAX_RULES);
        let mut seen_match = false;
        let (local, _) = compile_list(&self.rules, true, "local", limit, &mut seen_match)?;
        let remaining = limit.saturating_sub(local.len());
        let (subscription, diagnostics) = compile_list(
            &self.subscription_rules,
            false,
            "subscription",
            remaining,
            &mut seen_match,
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
        })
    }
}

impl CompiledRouting {
    pub fn decide(&self, mode: RoutingMode, context: &FlowContext<'_>) -> PolicyTarget {
        match mode {
            RoutingMode::Direct => PolicyTarget::Direct,
            RoutingMode::Global => PolicyTarget::Proxy,
            RoutingMode::Rule => {
                let domain = context
                    .domain
                    .map(|domain| domain.trim_end_matches('.').to_ascii_lowercase());
                for rule in &self.rules {
                    if rule.matches(context, domain.as_deref()) {
                        return rule.target;
                    }
                }
                // The recommendation approved for v1: an unmatched rule-mode flow is direct.
                PolicyTarget::Direct
            }
        }
    }

    /// Whether this policy can ever select the selected endpoint. Direct-only rule sets do not
    /// need an endpoint, which is what lets `direct` and direct-only `rule` run without a feed.
    pub fn requires_proxy(&self, mode: RoutingMode) -> bool {
        match mode {
            RoutingMode::Global => true,
            RoutingMode::Direct => false,
            RoutingMode::Rule => self
                .rules
                .iter()
                .any(|rule| rule.target == PolicyTarget::Proxy),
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
    Ip(IpNet),
    DstPort(u16),
    Match,
}

impl CompiledRule {
    fn matches(&self, context: &FlowContext<'_>, domain: Option<&str>) -> bool {
        match &self.matcher {
            Matcher::Match => true,
            Matcher::Domain(expected) => domain == Some(expected.as_str()),
            Matcher::DomainSuffix(suffix) => domain.is_some_and(|name| {
                name == suffix
                    || (name.len() > suffix.len()
                        && name.ends_with(suffix.as_str())
                        && name.as_bytes()[name.len() - suffix.len() - 1] == b'.')
            }),
            Matcher::DomainKeyword(keyword) => domain.is_some_and(|name| name.contains(keyword)),
            Matcher::Ip(net) => context.dest.is_some_and(|address| net.contains(address)),
            Matcher::DstPort(port) => context.port == *port,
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
        match parse_rule(line, strict) {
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
) -> std::result::Result<(CompiledRule, Option<String>), String> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    let Some(kind) = fields.first() else {
        return Err("empty rule".into());
    };
    let kind = kind.to_ascii_uppercase();
    let (matcher, target_index) = match kind.as_str() {
        "MATCH" => {
            if fields.len() != 2 {
                return Err("MATCH takes exactly one target".into());
            }
            (Matcher::Match, 1)
        }
        "DOMAIN" => {
            if fields.len() != 3 {
                return Err("DOMAIN takes a domain and a target".into());
            }
            (Matcher::Domain(normalize_domain(fields[1])?), 2)
        }
        "DOMAIN-SUFFIX" => {
            if fields.len() != 3 {
                return Err("DOMAIN-SUFFIX takes a suffix and a target".into());
            }
            (Matcher::DomainSuffix(normalize_suffix(fields[1])?), 2)
        }
        "DOMAIN-KEYWORD" => {
            if fields.len() != 3 {
                return Err("DOMAIN-KEYWORD takes a keyword and a target".into());
            }
            let keyword = normalize_keyword(fields[1])?;
            (Matcher::DomainKeyword(keyword), 2)
        }
        "IP-CIDR" | "IP-CIDR6" => {
            if fields.len() < 3 || fields.len() > 4 {
                return Err(format!(
                    "{kind} takes a CIDR, a target and optional no-resolve"
                ));
            }
            if fields.len() == 4 && !fields[3].eq_ignore_ascii_case("no-resolve") {
                return Err(format!("{kind} only accepts no-resolve as its option"));
            }
            let network = parse_ipnet(fields[1], kind == "IP-CIDR6")?;
            (Matcher::Ip(network), 2)
        }
        "DST-PORT" => {
            if fields.len() != 3 {
                return Err("DST-PORT takes a port and a target".into());
            }
            let port: u16 = fields[1]
                .parse()
                .map_err(|_| format!("invalid DST-PORT {}", fields[1]))?;
            if port == 0 {
                return Err("DST-PORT must be 1..=65535".into());
            }
            (Matcher::DstPort(port), 2)
        }
        other => return Err(format!("unsupported rule type {other}")),
    };
    let Some(raw_target) = fields.get(target_index) else {
        return Err("missing rule target".into());
    };
    let (target, normalized) = parse_target(raw_target, strict_target)?;
    Ok((CompiledRule { matcher, target }, normalized))
}

fn parse_target(
    raw: &str,
    strict: bool,
) -> std::result::Result<(PolicyTarget, Option<String>), String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("rule target is empty".into());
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
            "unsupported rule target '{value}'; expected DIRECT, PROXY or REJECT"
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
    let (address, prefix) = raw
        .split_once('/')
        .ok_or_else(|| format!("CIDR '{raw}' has no prefix"))?;
    let prefix: u8 = prefix
        .parse()
        .map_err(|_| format!("invalid CIDR prefix in '{raw}'"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(ip: &str, port: u16, domain: Option<&'a str>) -> FlowContext<'a> {
        FlowContext {
            dest: Some(ip.parse().expect("ip")),
            port,
            domain,
        }
    }

    #[test]
    fn defaults_to_global_for_old_documents() {
        let config: RoutingConfig = serde_json::from_str("{}").expect("default");
        assert_eq!(config.mode, RoutingMode::Global);
        assert!(config.rules.is_empty());
    }

    #[test]
    fn matches_domain_ip_and_port_in_order() {
        let config = RoutingConfig {
            mode: RoutingMode::Rule,
            rules: vec![
                "DOMAIN-SUFFIX,example.com,PROXY".into(),
                "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve".into(),
                "DST-PORT,443,DIRECT".into(),
                "MATCH,REJECT".into(),
            ],
            subscription_rules: Vec::new(),
        };
        let compiled = config.compile().expect("compiles");
        assert_eq!(
            compiled.decide(
                RoutingMode::Rule,
                &ctx("1.2.3.4", 80, Some("a.example.com"))
            ),
            PolicyTarget::Proxy
        );
        assert_eq!(
            compiled.decide(
                RoutingMode::Rule,
                &ctx("10.2.3.4", 80, Some("a.example.com"))
            ),
            PolicyTarget::Proxy
        );
        assert_eq!(
            compiled.decide(RoutingMode::Rule, &ctx("10.2.3.4", 80, None)),
            PolicyTarget::Direct
        );
        assert_eq!(
            compiled.decide(RoutingMode::Rule, &ctx("203.0.113.1", 443, None)),
            PolicyTarget::Direct
        );
        assert_eq!(
            compiled.decide(RoutingMode::Rule, &ctx("203.0.113.1", 80, None)),
            PolicyTarget::Reject
        );
        // Modes override the rule table.
        assert_eq!(
            compiled.decide(
                RoutingMode::Direct,
                &ctx("1.2.3.4", 80, Some("a.example.com"))
            ),
            PolicyTarget::Direct
        );
        assert_eq!(
            compiled.decide(RoutingMode::Global, &ctx("10.2.3.4", 80, None)),
            PolicyTarget::Proxy
        );
    }

    #[test]
    fn proxy_group_names_normalize_only_in_subscription_rules() {
        let local = RoutingConfig {
            rules: vec!["DOMAIN,example.com,SomeGroup".into()],
            ..RoutingConfig::default()
        };
        assert!(local.compile().is_err());

        let feed = RoutingConfig {
            subscription_rules: vec![
                "DOMAIN,example.com,🚀 节点选择".into(),
                "GEOIP,CN,DIRECT".into(),
                "IP-CIDR,192.168.0.0/16,DIRECT".into(),
            ],
            ..RoutingConfig::default()
        };
        let compiled = feed.compile().expect("lenient");
        assert_eq!(compiled.subscription_count, 2);
        assert_eq!(compiled.diagnostics.len(), 2);
        assert!(
            compiled
                .diagnostics
                .iter()
                .any(|item| item.reason.contains("unsupported rule type"))
        );
        assert!(
            compiled
                .diagnostics
                .iter()
                .any(|item| item.reason.contains("mapped to PROXY"))
        );
        assert_eq!(
            compiled.decide(RoutingMode::Rule, &ctx("1.2.3.4", 80, Some("example.com"))),
            PolicyTarget::Proxy
        );
        let pass = RoutingConfig {
            subscription_rules: vec!["DOMAIN,example.com,PASS".into()],
            ..RoutingConfig::default()
        };
        let compiled = pass.compile().expect("lenient");
        assert_eq!(compiled.subscription_count, 0);
        assert!(compiled.diagnostics[0].reason.contains("PASS"));
    }

    #[test]
    fn rejects_rule_after_match_and_ipv6_in_v4_cidr() {
        let after = RoutingConfig {
            rules: vec!["MATCH,DIRECT".into(), "DOMAIN,example.com,PROXY".into()],
            ..RoutingConfig::default()
        };
        assert!(after.compile().is_err());
        let wrong = RoutingConfig {
            rules: vec!["IP-CIDR,2001:db8::/32,DIRECT".into()],
            ..RoutingConfig::default()
        };
        assert!(wrong.compile().is_err());
        let v6 = RoutingConfig {
            rules: vec!["IP-CIDR6,2001:db8::/32,DIRECT".into()],
            ..RoutingConfig::default()
        };
        assert!(v6.compile().is_ok());
    }

    #[test]
    fn domain_suffix_requires_a_label_boundary() {
        let config = RoutingConfig {
            mode: RoutingMode::Rule,
            rules: vec![
                "DOMAIN-SUFFIX,example.com,DIRECT".into(),
                "MATCH,PROXY".into(),
            ],
            ..RoutingConfig::default()
        };
        let compiled = config.compile().expect("compiles");
        assert_eq!(
            compiled.decide(
                RoutingMode::Rule,
                &ctx("1.1.1.1", 80, Some("notexample.com"))
            ),
            PolicyTarget::Proxy
        );
        assert_eq!(
            compiled.decide(
                RoutingMode::Rule,
                &ctx("1.1.1.1", 80, Some("a.example.com"))
            ),
            PolicyTarget::Direct
        );
    }

    #[test]
    fn profile_rule_limit_is_enforced() {
        let local = RoutingConfig {
            rules: vec![
                "DOMAIN,a.example,DIRECT".into(),
                "DOMAIN,b.example,DIRECT".into(),
            ],
            ..RoutingConfig::default()
        };
        assert!(local.compile_with_limit(1).is_err());

        let feed = RoutingConfig {
            subscription_rules: vec![
                "DOMAIN,a.example,PROXY".into(),
                "DOMAIN,b.example,PROXY".into(),
            ],
            ..RoutingConfig::default()
        };
        let compiled = feed.compile_with_limit(1).expect("lenient");
        assert_eq!(compiled.subscription_count, 1);
        assert!(compiled.diagnostics[0].reason.contains("rule limit 1"));
    }

    #[test]
    fn local_match_terminates_subscription_rules() {
        let config = RoutingConfig {
            mode: RoutingMode::Rule,
            rules: vec!["MATCH,DIRECT".into()],
            subscription_rules: vec![
                "DOMAIN,example.com,PROXY".into(),
                "IP-CIDR,203.0.113.0/24,PROXY".into(),
            ],
        };
        let compiled = config.compile().expect("compiles");
        assert_eq!(compiled.local_count, 1);
        assert_eq!(compiled.subscription_count, 0);
        assert!(!compiled.requires_proxy(RoutingMode::Rule));
        assert_eq!(compiled.diagnostics.len(), 2);
        assert!(
            compiled
                .diagnostics
                .iter()
                .all(|item| item.source == "subscription" && item.reason.contains("after MATCH"))
        );
        assert_eq!(
            compiled.decide(
                RoutingMode::Rule,
                &ctx("203.0.113.1", 80, Some("example.com"))
            ),
            PolicyTarget::Direct
        );
    }

    #[test]
    fn local_match_proxy_still_requires_an_endpoint() {
        let config = RoutingConfig {
            mode: RoutingMode::Rule,
            rules: vec!["MATCH,PROXY".into()],
            subscription_rules: vec!["DOMAIN,example.com,DIRECT".into()],
        };
        let compiled = config.compile().expect("compiles");
        assert!(compiled.requires_proxy(RoutingMode::Rule));
        assert_eq!(compiled.subscription_count, 0);
    }
}
