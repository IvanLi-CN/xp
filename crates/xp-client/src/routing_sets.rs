//! Rule-provider and GeoIP compilation for `routing.rs`.
//!
//! Kept beside the rule parser so the main module stays inside the source budget. The
//! parent supplies the matcher parser and the flow types; this module expands provider
//! payloads into compact sets and GeoIP tables into merged ranges.

use super::routing_parse::{
    mask_v4, mask_v6, parse_cidr_any, parse_logic, parse_matcher, split_rule_fields,
};
use super::{
    FlowContext, IpNet, MAX_GEOIP_ENTRIES, MAX_GEOIP_RAW_ENTRIES, MAX_RULE_LINE_BYTES,
    MAX_RULE_SET_ENTRIES, Matcher, RuleDiagnostic, RuleProvider, RuleProviderBehavior,
    push_diagnostic,
};
use anyhow::Result;
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;

pub(super) struct CompileContext<'a> {
    pub(super) rule_sets: &'a BTreeMap<String, Arc<CompiledRuleSet>>,
    pub(super) geoip: &'a BTreeMap<String, Arc<GeoIpTable>>,
}

#[derive(Debug, Clone, Default)]
struct IpRanges {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl IpRanges {
    fn push(&mut self, net: IpNet) {
        match net {
            IpNet::V4 { network, prefix } => {
                self.v4.push((network, network | !mask_v4(prefix)));
            }
            IpNet::V6 { network, prefix } => {
                self.v6.push((network, network | !mask_v6(prefix)));
            }
        }
    }

    fn finish(&mut self) {
        merge_ranges_v4(&mut self.v4);
        merge_ranges_v6(&mut self.v6);
    }

    fn contains(&self, address: IpAddr) -> bool {
        match address {
            IpAddr::V4(address) => range_contains_v4(&self.v4, u32::from(address)),
            IpAddr::V6(address) => range_contains_v6(&self.v6, u128::from(address)),
        }
    }

    fn is_empty(&self) -> bool {
        self.v4.is_empty() && self.v6.is_empty()
    }
}

fn merge_ranges_v4(ranges: &mut Vec<(u32, u32)>) {
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges.drain(..) {
        if let Some(last) = merged.last_mut()
            && start <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    *ranges = merged;
}

fn merge_ranges_v6(ranges: &mut Vec<(u128, u128)>) {
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut merged: Vec<(u128, u128)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges.drain(..) {
        if let Some(last) = merged.last_mut()
            && start <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    *ranges = merged;
}

fn range_contains_v4(ranges: &[(u32, u32)], value: u32) -> bool {
    let index = ranges.partition_point(|(start, _)| *start <= value);
    index > 0 && value <= ranges[index - 1].1
}

fn range_contains_v6(ranges: &[(u128, u128)], value: u128) -> bool {
    let index = ranges.partition_point(|(start, _)| *start <= value);
    index > 0 && value <= ranges[index - 1].1
}

#[derive(Debug, Clone)]
pub(super) struct GeoIpTable {
    ranges: IpRanges,
}

impl GeoIpTable {
    fn from_cidrs(cidrs: &[String]) -> std::result::Result<Self, String> {
        let mut ranges = IpRanges::default();
        for raw in cidrs {
            let raw = raw.trim();
            if raw.is_empty() || raw.starts_with('#') {
                continue;
            }
            ranges.push(parse_cidr_any(raw)?);
        }
        ranges.finish();
        Ok(Self { ranges })
    }

    pub(super) fn contains(&self, address: IpAddr) -> bool {
        self.ranges.contains(address)
    }

    pub(super) fn range_count(&self) -> usize {
        self.ranges.v4.len() + self.ranges.v6.len()
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct CompiledRuleSet {
    domains: HashSet<String>,
    suffixes: HashSet<String>,
    keywords: Vec<String>,
    ips: IpRanges,
    geoip: Vec<(Arc<GeoIpTable>, bool, bool)>,
    other: Vec<Matcher>,
}

impl CompiledRuleSet {
    pub(super) fn matches_without_dest(
        &self,
        context: &FlowContext<'_>,
        domain: Option<&str>,
    ) -> bool {
        if let Some(domain) = domain {
            if self.domains.contains(domain) || suffix_in_set(&self.suffixes, domain) {
                return true;
            }
            if self.keywords.iter().any(|keyword| domain.contains(keyword)) {
                return true;
            }
        }
        if self.geoip.iter().any(|(table, source, _)| {
            *source && context.src.is_some_and(|address| table.contains(address))
        }) {
            return true;
        }
        self.other.iter().any(|matcher| {
            !matcher.needs_dest_resolve(context, domain) && matcher.matches(context, domain)
        })
    }

    pub(super) fn has_resolvable_dest(&self) -> bool {
        !self.ips.is_empty()
            || self
                .geoip
                .iter()
                .any(|(_, source, no_resolve)| !source && !no_resolve)
            || self.other.iter().any(Matcher::has_resolvable_dest)
    }

    pub(super) fn matches(&self, context: &FlowContext<'_>, domain: Option<&str>) -> bool {
        if let Some(domain) = domain {
            if self.domains.contains(domain) || suffix_in_set(&self.suffixes, domain) {
                return true;
            }
            if self.keywords.iter().any(|keyword| domain.contains(keyword)) {
                return true;
            }
        }
        if context
            .dest
            .is_some_and(|address| self.ips.contains(address))
        {
            return true;
        }
        if self.geoip.iter().any(|(table, source, _)| {
            let address = if *source { context.src } else { context.dest };
            address.is_some_and(|address| table.contains(address))
        }) {
            return true;
        }
        self.other
            .iter()
            .any(|matcher| matcher.matches(context, domain))
    }
}

fn suffix_in_set(suffixes: &HashSet<String>, domain: &str) -> bool {
    let mut rest = domain;
    loop {
        if suffixes.contains(rest) {
            return true;
        }
        let Some((_, tail)) = rest.split_once('.') else {
            return false;
        };
        rest = tail;
    }
}

pub(super) fn compile_geoip(
    geoip: &BTreeMap<String, Vec<String>>,
) -> Result<BTreeMap<String, Arc<GeoIpTable>>> {
    let total: usize = geoip.values().map(Vec::len).sum();
    anyhow::ensure!(
        total <= MAX_GEOIP_RAW_ENTRIES,
        "geoip database has {total} entries, over the {MAX_GEOIP_RAW_ENTRIES} raw entry limit"
    );
    let mut compiled = BTreeMap::new();
    let mut merged_total = 0usize;
    for (country, cidrs) in geoip {
        let country = country.trim().to_ascii_lowercase();
        anyhow::ensure!(!country.is_empty(), "geoip country code is empty");
        anyhow::ensure!(
            !compiled.contains_key(&country),
            "geoip country code '{country}' is duplicated"
        );
        let table = GeoIpTable::from_cidrs(cidrs)
            .map_err(|reason| anyhow::anyhow!("geoip {country}: {reason}"))?;
        merged_total += table.range_count();
        anyhow::ensure!(
            merged_total <= MAX_GEOIP_ENTRIES,
            "geoip database has {merged_total} merged ranges, over the {MAX_GEOIP_ENTRIES} limit"
        );
        compiled.insert(country, Arc::new(table));
    }
    Ok(compiled)
}

pub(super) fn compile_rule_sets(
    providers: &BTreeMap<String, RuleProvider>,
    geoip: &BTreeMap<String, Arc<GeoIpTable>>,
    diagnostics: &mut Vec<RuleDiagnostic>,
) -> Result<BTreeMap<String, Arc<CompiledRuleSet>>> {
    let total: usize = providers
        .values()
        .map(|provider| provider.payload.len())
        .sum();
    anyhow::ensure!(
        total <= MAX_RULE_SET_ENTRIES,
        "rule-providers have {total} entries, over the {MAX_RULE_SET_ENTRIES} entry limit"
    );
    let empty_sets = BTreeMap::new();
    let context = CompileContext {
        rule_sets: &empty_sets,
        geoip,
    };
    let mut compiled = BTreeMap::new();
    for (name, provider) in providers {
        let source = format!("provider:{name}");
        let mut set = CompiledRuleSet::default();
        for (line_number, raw) in provider.payload.iter().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line_number = line_number + 1;
            if line.len() > MAX_RULE_LINE_BYTES {
                push_diagnostic(
                    diagnostics,
                    &source,
                    line_number,
                    format!("rule line exceeds {MAX_RULE_LINE_BYTES} bytes"),
                );
                continue;
            }
            let parsed = match provider.behavior {
                RuleProviderBehavior::Ipcidr => parse_cidr_any(line).map(|net| {
                    set.ips.push(net);
                    Vec::new()
                }),
                RuleProviderBehavior::Classical => {
                    parse_provider_matcher(line, &context).map(|matcher| vec![matcher])
                }
                RuleProviderBehavior::Domain => domain_set_matchers(line, &context),
            };
            let matchers = match parsed {
                Ok(matchers) => matchers,
                Err(reason) => {
                    push_diagnostic(diagnostics, &source, line_number, reason);
                    continue;
                }
            };
            for matcher in matchers {
                match matcher {
                    Matcher::Domain(domain) => {
                        set.domains.insert(domain);
                    }
                    Matcher::DomainSuffix(suffix) => {
                        set.suffixes.insert(suffix);
                    }
                    Matcher::DomainKeyword(keyword) => set.keywords.push(keyword),
                    Matcher::Ip {
                        net,
                        source: false,
                        no_resolve: false,
                    } => set.ips.push(net),
                    Matcher::GeoIp {
                        table,
                        source,
                        no_resolve,
                    } => set.geoip.push((table, source, no_resolve)),
                    other => set.other.push(other),
                }
            }
        }
        set.ips.finish();
        compiled.insert(name.clone(), Arc::new(set));
    }
    Ok(compiled)
}

fn parse_provider_matcher(
    line: &str,
    context: &CompileContext<'_>,
) -> std::result::Result<Matcher, String> {
    let fields = split_rule_fields(line, false);
    let Some(kind) = fields.first() else {
        return Err("empty rule".into());
    };
    let kind = kind.to_ascii_uppercase();
    if kind == "MATCH" {
        return Err("MATCH is not allowed in a rule-provider".into());
    }
    if matches!(kind.as_str(), "AND" | "OR" | "NOT") {
        let payload = fields.get(1).copied().unwrap_or("");
        return parse_logic(&kind, payload, context, false, 0);
    }
    if fields.len() < 2 {
        return Err(format!("{kind} needs a payload"));
    }
    parse_matcher(&kind, fields[1], &fields[2..], context, false)
}

fn domain_set_matchers(
    line: &str,
    context: &CompileContext<'_>,
) -> std::result::Result<Vec<Matcher>, String> {
    let line = line.trim().to_ascii_lowercase();
    if let Some(domain) = line.strip_prefix("+.") {
        return Ok(vec![
            parse_matcher("DOMAIN", domain, &[], context, false)?,
            parse_matcher("DOMAIN-SUFFIX", domain, &[], context, false)?,
        ]);
    }
    if let Some(domain) = line.strip_prefix('.') {
        let matcher = parse_matcher("DOMAIN-SUFFIX", domain, &[], context, false)?;
        return Ok(vec![match matcher {
            Matcher::DomainSuffix(suffix) => Matcher::DomainSuffixOnly(suffix),
            other => other,
        }]);
    }
    if line.contains('*') || line.contains('?') {
        return Ok(vec![parse_matcher(
            "DOMAIN-WILDCARD",
            &line,
            &[],
            context,
            false,
        )?]);
    }
    Ok(vec![parse_matcher("DOMAIN", &line, &[], context, false)?])
}
