//! Rule parsing helpers for `routing.rs`.
//!
//! Kept in a sibling module so the routing engine stays inside the source budget while
//! the parser keeps its strict/lenient split and Mihomo-compatible field rules.

use super::{
    CompileContext, CompiledGroups, CompiledRule, IpNet, IpSuffix, LogicOp, MAX_LOGIC_DEPTH,
    Matcher, PolicyTarget,
};
use regex::RegexBuilder;
use std::net::IpAddr;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(super) struct PortRanges(Vec<(u16, u16)>);

impl PortRanges {
    pub(super) fn parse(raw: &str) -> std::result::Result<Self, String> {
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

    pub(super) fn contains(&self, port: u16) -> bool {
        self.0
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&port))
    }
}

pub(super) fn wildcard_matches(pattern: &str, value: &str) -> bool {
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

pub(super) fn mask_v4(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

pub(super) fn mask_v6(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

pub(super) fn parse_rule(
    line: &str,
    strict_target: bool,
    groups: &CompiledGroups,
    context: &CompileContext<'_>,
) -> std::result::Result<(CompiledRule, Option<String>), String> {
    let fields = if is_domain_regex_line(line) {
        split_domain_regex_rule(line, groups, strict_target)?
    } else {
        split_rule_fields(line, true)
    };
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
                source: String::new(),
                line: 0,
                raw: String::new(),
            },
            normalized,
        ));
    }
    if fields.len() < 3 {
        return Err(format!("{kind} needs a payload and a target"));
    }
    let matcher = if matches!(kind.as_str(), "AND" | "OR" | "NOT") {
        if strict_target && fields.len() > 3 {
            return Err(format!("{kind} takes no extra parameters"));
        }
        parse_logic(&kind, fields[1], context, strict_target, 0)?
    } else {
        parse_matcher(&kind, fields[1], &fields[3..], context, strict_target)?
    };
    let (target, normalized) = parse_target(fields[2], strict_target, groups)?;
    Ok((
        CompiledRule {
            matcher,
            target,
            source: String::new(),
            line: 0,
            raw: String::new(),
        },
        normalized,
    ))
}

pub(super) fn parse_matcher(
    kind: &str,
    payload: &str,
    params: &[&str],
    context: &CompileContext<'_>,
    strict: bool,
) -> std::result::Result<Matcher, String> {
    match kind {
        "DOMAIN" => {
            reject_params(kind, params, strict)?;
            Ok(Matcher::Domain(normalize_domain(payload)?))
        }
        "DOMAIN-SUFFIX" => {
            reject_params(kind, params, strict)?;
            let value = payload.trim();
            if value.contains('*') || value.contains('?') {
                Ok(Matcher::DomainWildcard(normalize_keyword(value)?))
            } else {
                Ok(Matcher::DomainSuffix(normalize_suffix(value)?))
            }
        }
        "DOMAIN-KEYWORD" => {
            reject_params(kind, params, strict)?;
            Ok(Matcher::DomainKeyword(normalize_keyword(payload)?))
        }
        "DOMAIN-WILDCARD" => {
            reject_params(kind, params, strict)?;
            Ok(Matcher::DomainWildcard(normalize_keyword(payload)?))
        }
        "DOMAIN-REGEX" => {
            reject_params(kind, params, strict)?;
            let pattern = payload.trim();
            if pattern.is_empty() {
                return Err("DOMAIN-REGEX payload is empty".into());
            }
            let regex = RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .map_err(|error| format!("invalid DOMAIN-REGEX: {error}"))?;
            Ok(Matcher::DomainRegex(regex))
        }
        "IP-CIDR" | "IP-CIDR6" | "SRC-IP-CIDR" | "SRC-IP-CIDR6" => {
            let (source, no_resolve) = parse_ip_params(params)?;
            let source = source || kind.starts_with("SRC-");
            let net = if kind.ends_with('6') {
                parse_ipnet(payload, true)?
            } else {
                parse_ipnet_auto(payload)?
            };
            Ok(Matcher::Ip {
                net,
                source,
                no_resolve,
            })
        }
        "IP-SUFFIX" | "SRC-IP-SUFFIX" => {
            let (source, no_resolve) = parse_ip_params(params)?;
            let source = source || kind.starts_with("SRC-");
            Ok(Matcher::IpSuffix {
                suffix: parse_ip_suffix(payload)?,
                source,
                no_resolve,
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
            reject_params(kind, params, strict)?;
            let value = payload.trim().to_ascii_lowercase();
            if value != "tcp" && value != "udp" {
                return Err(format!("NETWORK only accepts tcp or udp, got '{payload}'"));
            }
            Ok(Matcher::Network(value))
        }
        "IN-TYPE" => {
            reject_params(kind, params, strict)?;
            let value = payload.trim();
            if value.is_empty() {
                return Err("IN-TYPE payload is empty".into());
            }
            Ok(Matcher::Inbound(value.to_owned()))
        }
        "PROCESS-NAME" => {
            reject_params(kind, params, strict)?;
            let value = payload.trim();
            if value.is_empty() {
                return Err("PROCESS-NAME payload is empty".into());
            }
            Ok(Matcher::ProcessName(value.to_ascii_lowercase()))
        }
        "GEOIP" | "SRC-GEOIP" => {
            let (source, no_resolve) = parse_ip_params(params)?;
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
                no_resolve,
            })
        }
        "RULE-SET" => {
            let (source, no_resolve) = parse_ip_params(params)?;
            let name = payload.trim();
            if name.is_empty() {
                return Err("RULE-SET provider name is empty".into());
            }
            let Some(rule_set) = context.rule_sets.get(name) else {
                return Err(format!("unknown rule-provider '{name}'"));
            };
            Ok(Matcher::RuleSet {
                set: Arc::clone(rule_set),
                source,
                no_resolve,
            })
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

fn reject_params(kind: &str, params: &[&str], strict: bool) -> std::result::Result<(), String> {
    if strict && !params.is_empty() {
        return Err(format!("{kind} takes no extra parameters"));
    }
    Ok(())
}

pub(super) fn parse_logic(
    kind: &str,
    payload: &str,
    context: &CompileContext<'_>,
    strict: bool,
    depth: usize,
) -> std::result::Result<Matcher, String> {
    if depth >= MAX_LOGIC_DEPTH {
        return Err(format!("logic rule nesting exceeds {MAX_LOGIC_DEPTH}"));
    }
    let payload = payload.trim();
    let Some(inner) = payload
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
    else {
        return Err(format!("{kind} payload must be wrapped in parentheses"));
    };
    let mut parts = Vec::new();
    struct Frame {
        start: usize,
        regex_mode: bool,
        regex_decided: bool,
        escaped: bool,
        in_class: bool,
    }
    let mut frames: Vec<Frame> = Vec::new();
    for (index, ch) in inner.char_indices() {
        let Some(frame) = frames.last_mut() else {
            match ch {
                '(' => frames.push(Frame {
                    start: index + 1,
                    regex_mode: false,
                    regex_decided: false,
                    escaped: false,
                    in_class: false,
                }),
                ')' => return Err(format!("{kind} has an unmatched ')'")),
                _ => {}
            }
            continue;
        };
        if frame.regex_mode {
            if frame.escaped {
                frame.escaped = false;
                continue;
            }
            if ch == '\\' {
                frame.escaped = true;
                continue;
            }
            if frame.in_class {
                if ch == ']' {
                    frame.in_class = false;
                }
                continue;
            }
            if ch == '[' {
                frame.in_class = true;
                continue;
            }
            match ch {
                '(' => frames.push(Frame {
                    start: index + 1,
                    regex_mode: true,
                    regex_decided: true,
                    escaped: false,
                    in_class: false,
                }),
                ')' => {
                    let closed = frames.pop().expect("frame");
                    if frames.is_empty() {
                        parts.push(&inner[closed.start..index]);
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch == ',' && !frame.regex_decided {
            frame.regex_mode = inner[frame.start..index]
                .trim()
                .eq_ignore_ascii_case("DOMAIN-REGEX");
            frame.regex_decided = true;
            continue;
        }
        match ch {
            '(' => frames.push(Frame {
                start: index + 1,
                regex_mode: false,
                regex_decided: false,
                escaped: false,
                in_class: false,
            }),
            ')' => {
                let closed = frames.pop().expect("frame");
                if frames.is_empty() {
                    parts.push(&inner[closed.start..index]);
                }
            }
            _ => {}
        }
    }
    if !frames.is_empty() {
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
        let fields = split_rule_fields(part, false);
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
            if strict && fields.len() > 2 {
                return Err(format!("{sub_kind} takes no extra parameters"));
            }
            parse_logic(&sub_kind, fields[1], context, strict, depth + 1)?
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
    let mut escaped = false;
    let mut in_class = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            continue;
        }
        if ch == '[' {
            in_class = true;
            continue;
        }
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

/// Splits a rule line while keeping a `DOMAIN-REGEX` payload intact. A regex may contain
/// commas, parentheses and escapes, so the normal top-level comma splitter would corrupt it.
pub(super) fn split_rule_fields(line: &str, has_target: bool) -> Vec<&str> {
    let trimmed = line.trim();
    if trimmed
        .get(..12)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("DOMAIN-REGEX"))
        && trimmed.as_bytes().get(12) == Some(&b',')
    {
        let rest = &trimmed[13..];
        if has_target {
            if let Some((regex, target)) = rest.rsplit_once(',') {
                return vec!["DOMAIN-REGEX", regex.trim(), target.trim()];
            }
        } else {
            return vec!["DOMAIN-REGEX", rest.trim()];
        }
    }
    split_top_level(trimmed)
}

fn is_domain_regex_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed
        .get(..12)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("DOMAIN-REGEX"))
        && trimmed.as_bytes().get(12) == Some(&b',')
}

fn is_known_target(value: &str, groups: &CompiledGroups) -> bool {
    groups.lookup(value).is_some()
        || matches!(
            value.to_ascii_uppercase().as_str(),
            "DIRECT" | "PROXY" | "REJECT" | "REJECT-DROP" | "PASS"
        )
}

fn split_domain_regex_rule<'a>(
    line: &'a str,
    groups: &CompiledGroups,
    strict_target: bool,
) -> std::result::Result<Vec<&'a str>, String> {
    let trimmed = line.trim();
    let rest = &trimmed[13..];
    let tokens: Vec<&str> = rest.split(',').map(str::trim).collect();
    let Some((last, earlier)) = tokens.split_last() else {
        return Err("DOMAIN-REGEX needs a regex and target".into());
    };
    if earlier.is_empty() || last.is_empty() {
        return Err("DOMAIN-REGEX needs a regex and target".into());
    }
    let known_last = is_known_target(last, groups);
    let regex_meta = last.chars().any(|ch| "^$.*+?[](){}|\\".contains(ch));
    if !known_last && regex_meta {
        return Err(format!(
            "DOMAIN-REGEX has invalid or missing target '{last}'"
        ));
    }
    if !known_last && strict_target && last.chars().any(char::is_whitespace) {
        return Err(format!(
            "DOMAIN-REGEX has invalid or missing target '{last}'"
        ));
    }
    let Some((regex, _)) = rest.rsplit_once(',') else {
        return Err("DOMAIN-REGEX needs a regex and target".into());
    };
    let regex = regex.trim();
    if regex.is_empty() {
        return Err("DOMAIN-REGEX regex is empty".into());
    }
    Ok(vec!["DOMAIN-REGEX", regex, last])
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

fn parse_ipnet_auto(raw: &str) -> std::result::Result<IpNet, String> {
    let (address, prefix) = match raw.split_once('/') {
        Some((address, prefix)) => (
            address,
            Some(
                prefix
                    .parse::<u8>()
                    .map_err(|_| format!("invalid CIDR prefix in '{raw}'"))?,
            ),
        ),
        None => (raw, None),
    };
    let address: IpAddr = address
        .parse()
        .map_err(|_| format!("invalid CIDR address '{address}'"))?;
    match address {
        IpAddr::V4(address) => {
            let prefix = prefix.unwrap_or(32);
            if prefix > 32 {
                return Err(format!("IPv4 prefix {prefix} is outside 0..=32"));
            }
            Ok(IpNet::V4 {
                network: u32::from(address) & mask_v4(prefix),
                prefix,
            })
        }
        IpAddr::V6(address) => {
            let prefix = prefix.unwrap_or(128);
            if prefix > 128 {
                return Err(format!("IPv6 prefix {prefix} is outside 0..=128"));
            }
            Ok(IpNet::V6 {
                network: u128::from(address) & mask_v6(prefix),
                prefix,
            })
        }
    }
}

fn parse_ip_suffix(raw: &str) -> std::result::Result<IpSuffix, String> {
    let raw = raw.trim();
    let (address, prefix) = match raw.split_once('/') {
        Some((address, prefix)) => (
            address,
            prefix
                .parse::<u8>()
                .map_err(|_| format!("invalid suffix prefix in '{raw}'"))?,
        ),
        None => (raw, if raw.contains(':') { 128 } else { 32 }),
    };
    let address: IpAddr = address
        .parse()
        .map_err(|_| format!("invalid suffix address '{address}'"))?;
    match address {
        IpAddr::V4(address) => {
            if prefix > 32 {
                return Err(format!("IPv4 suffix prefix {prefix} is outside 0..=32"));
            }
            Ok(IpSuffix::V4 {
                address: u32::from(address),
                bits: prefix,
            })
        }
        IpAddr::V6(address) => {
            if prefix > 128 {
                return Err(format!("IPv6 suffix prefix {prefix} is outside 0..=128"));
            }
            Ok(IpSuffix::V6 {
                address: u128::from(address),
                bits: prefix,
            })
        }
    }
}

pub(super) fn parse_cidr_any(raw: &str) -> std::result::Result<IpNet, String> {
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
