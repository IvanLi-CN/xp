//! HTTP provider and GeoIP resolution for Mihomo subscriptions.
//!
//! Kept beside `subscription.rs` so the importer stays inside the source budget. The
//! importer hands in the parsed YAML document and request headers; this module fetches
//! proxy providers, rule-provider payloads and the GeoIP database referenced by the rules.

use crate::routing::{MAX_GEOIP_ENTRIES, MAX_RULE_SET_ENTRIES, RuleProvider, RuleProviderBehavior};
use anyhow::{Context, Result, bail};
use maxminddb::{Reader as MmdbReader, WithinOptions};
use regex::Regex;
use serde_yaml_ng::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

pub(crate) const DEFAULT_GEOIP_MMDB_URL: &str =
    "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest/geoip.metadb";
const MAX_PROXY_PROVIDERS: usize = 32;
const MAX_RULE_PROVIDERS: usize = 128;
pub(crate) const MAX_PROVIDER_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_PROXY_ENTRIES: usize = 4096;
pub(super) const RESOLVE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_GEOIP_SCANNED_NETWORKS: usize = 2_000_000;
const GEOIP_SCAN_TIMEOUT: Duration = Duration::from_secs(30);

/// Rejects YAML anchors and aliases before serde_yaml_ng expands them into independent
/// values. Provider bodies have no legitimate need for aliases, and an alias tree can grow
/// far past the byte cap before the parser reports a value.
pub(super) fn reject_yaml_aliases(body: &str) -> Result<()> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut block_indent: Option<usize> = None;
    let mut flow_depth = 0usize;
    for line in body.lines() {
        let indent = line.chars().take_while(|ch| *ch == ' ').count();
        let line = if indent == 0
            && let Some(rest) = line
                .strip_prefix("---")
                .or_else(|| line.strip_prefix("..."))
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            in_single = false;
            in_double = false;
            escaped = false;
            flow_depth = 0;
            rest
        } else {
            line
        };
        if let Some(base) = block_indent {
            if line.trim().is_empty() || indent > base {
                continue;
            }
            block_indent = None;
        }
        let mut at_node_start = !(in_single || in_double);
        let mut in_tag = false;
        let mut prev: Option<char> = None;
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_double {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_double = false;
                    prev = Some(ch);
                }
                continue;
            }
            if in_single {
                if ch == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                    } else {
                        in_single = false;
                        prev = Some(ch);
                    }
                }
                continue;
            }
            if in_tag {
                if ch.is_whitespace() {
                    in_tag = false;
                    at_node_start = true;
                }
                prev = Some(ch);
                continue;
            }
            if ch == '#' && prev.is_none_or(|value| value.is_whitespace()) {
                break;
            }
            if ch.is_whitespace() {
                prev = Some(ch);
                continue;
            }
            if at_node_start {
                match ch {
                    '"' => {
                        in_double = true;
                        at_node_start = false;
                    }
                    '\'' => {
                        in_single = true;
                        at_node_start = false;
                    }
                    '&' | '*' => {
                        bail!("YAML anchors and aliases are not supported in subscriptions");
                    }
                    '!' => {
                        in_tag = true;
                        at_node_start = false;
                    }
                    '[' | '{' => {
                        flow_depth += 1;
                        at_node_start = true;
                    }
                    ']' | '}' => {
                        flow_depth = flow_depth.saturating_sub(1);
                        at_node_start = false;
                    }
                    ',' if flow_depth > 0 => at_node_start = true,
                    '-' if chars.peek().is_none_or(|value| value.is_whitespace()) => {
                        at_node_start = true;
                    }
                    '?' if chars.peek().is_none_or(|value| {
                        value.is_whitespace()
                            || (flow_depth > 0
                                && matches!(value, '&' | '*' | '!' | '[' | '{' | '\'' | '"'))
                    }) =>
                    {
                        at_node_start = true;
                    }
                    ':' if chars.peek().is_none_or(|value| {
                        value.is_whitespace()
                            || (flow_depth > 0
                                && matches!(
                                    value,
                                    '[' | '{' | ',' | ']' | '}' | '*' | '&' | '\'' | '"'
                                ))
                    }) =>
                    {
                        at_node_start = true;
                    }
                    '|' | '>' => {
                        let rest = chars.clone().collect::<String>();
                        let rest = rest.split('#').next().unwrap_or("").trim();
                        if rest.is_empty()
                            || rest
                                .chars()
                                .all(|value| value == '-' || value == '+' || value.is_ascii_digit())
                        {
                            block_indent = Some(indent);
                            break;
                        }
                        at_node_start = false;
                    }
                    _ => at_node_start = false,
                }
                prev = Some(ch);
                continue;
            }
            match ch {
                ':' if chars.peek().is_none_or(|value| {
                    value.is_whitespace()
                        || (flow_depth > 0
                            && matches!(
                                value,
                                '[' | '{' | ',' | ']' | '}' | '*' | '&' | '\'' | '"'
                            ))
                }) =>
                {
                    at_node_start = true;
                }
                ',' if flow_depth > 0 => at_node_start = true,
                ']' | '}' if flow_depth > 0 => {
                    flow_depth = flow_depth.saturating_sub(1);
                    at_node_start = false;
                }
                '[' | '{' if flow_depth > 0 => {
                    flow_depth += 1;
                    at_node_start = true;
                }
                _ => {}
            }
            prev = Some(ch);
        }
    }
    Ok(())
}

pub(super) async fn fetch_proxy_providers(
    document: &Value,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
) -> Result<BTreeMap<String, Vec<Value>>> {
    let Some(providers) = document.get("proxy-providers").and_then(Value::as_mapping) else {
        return Ok(BTreeMap::new());
    };
    anyhow::ensure!(
        providers.len() <= MAX_PROXY_PROVIDERS,
        "proxy-providers declare {} entries, over the {MAX_PROXY_PROVIDERS} limit",
        providers.len()
    );
    let mut resolved = BTreeMap::new();
    let mut total_bytes = 0usize;
    let mut total_entries = 0usize;
    for (key, spec) in providers {
        let name = key
            .as_str()
            .context("proxy-provider name is not a string")?;
        let kind = spec.get("type").and_then(Value::as_str).unwrap_or("http");
        if kind != "http" {
            anyhow::bail!("proxy-provider '{name}' uses unsupported type '{kind}'");
        }
        let url = spec
            .get("url")
            .and_then(Value::as_str)
            .with_context(|| format!("proxy-provider '{name}' has no url"))?;
        let body = crate::fetch::fetch_text_with_options_public(url, headers, fetch_options)
            .await
            .with_context(|| format!("fetch proxy-provider '{name}'"))?;
        total_bytes = total_bytes
            .checked_add(body.len())
            .context("proxy-provider total size overflow")?;
        anyhow::ensure!(
            total_bytes <= MAX_PROVIDER_TOTAL_BYTES,
            "proxy-provider bodies exceed the {MAX_PROVIDER_TOTAL_BYTES} byte cap"
        );
        reject_yaml_aliases(&body).with_context(|| format!("parse proxy-provider '{name}'"))?;
        let provider: Value = serde_yaml_ng::from_str(&body)
            .with_context(|| format!("parse proxy-provider '{name}'"))?;
        let proxies = match provider.get("proxies") {
            Some(value) => value
                .as_sequence()
                .cloned()
                .with_context(|| format!("proxy-provider '{name}' proxies is not a list"))?,
            None => Vec::new(),
        };
        anyhow::ensure!(
            proxies.len() <= MAX_PROXY_ENTRIES,
            "proxy-provider '{name}' has {} proxies, over the {MAX_PROXY_ENTRIES} limit",
            proxies.len()
        );
        total_entries = total_entries
            .checked_add(proxies.len())
            .context("proxy-provider entry count overflow")?;
        anyhow::ensure!(
            total_entries <= MAX_PROXY_ENTRIES,
            "proxy-providers have {total_entries} proxies, over the {MAX_PROXY_ENTRIES} limit"
        );
        resolved.insert(name.to_owned(), proxies);
    }
    Ok(resolved)
}

pub(super) async fn fetch_rule_providers(
    document: &Value,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
) -> Result<BTreeMap<String, RuleProvider>> {
    let Some(providers) = document.get("rule-providers").and_then(Value::as_mapping) else {
        return Ok(BTreeMap::new());
    };
    anyhow::ensure!(
        providers.len() <= MAX_RULE_PROVIDERS,
        "rule-providers declare {} entries, over the {MAX_RULE_PROVIDERS} limit",
        providers.len()
    );
    let mut specs = Vec::new();
    for (key, spec) in providers {
        let name = key.as_str().context("rule-provider name is not a string")?;
        let kind = spec.get("type").and_then(Value::as_str).unwrap_or("http");
        if kind != "http" {
            anyhow::bail!("rule-provider '{name}' uses unsupported type '{kind}'");
        }
        let url = spec
            .get("url")
            .and_then(Value::as_str)
            .with_context(|| format!("rule-provider '{name}' has no url"))?;
        let behavior = match spec
            .get("behavior")
            .and_then(Value::as_str)
            .unwrap_or("classical")
        {
            "classical" => RuleProviderBehavior::Classical,
            "ipcidr" => RuleProviderBehavior::Ipcidr,
            "domain" => RuleProviderBehavior::Domain,
            other => anyhow::bail!("rule-provider '{name}' uses unsupported behavior '{other}'"),
        };
        specs.push((name.to_owned(), url.to_owned(), behavior));
    }
    let urls = specs
        .iter()
        .map(|(name, url, _)| (name.clone(), url.clone()))
        .collect();
    let bodies = fetch_text_batch(urls, headers, fetch_options).await?;
    let mut resolved = BTreeMap::new();
    let mut total_entries = 0usize;
    for (name, _, behavior) in specs {
        let body = bodies
            .get(&name)
            .with_context(|| format!("rule-provider '{name}' was not fetched"))?;
        let payload = parse_rule_provider_payload(body)
            .with_context(|| format!("parse rule-provider '{name}'"))?;
        total_entries = total_entries
            .checked_add(payload.len())
            .context("rule-provider entry count overflow")?;
        anyhow::ensure!(
            total_entries <= MAX_RULE_SET_ENTRIES,
            "rule-providers have {total_entries} entries, over the \
             {MAX_RULE_SET_ENTRIES} entry limit"
        );
        resolved.insert(name, RuleProvider { behavior, payload });
    }
    Ok(resolved)
}

async fn fetch_text_batch(
    urls: Vec<(String, String)>,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let mut total_bytes = 0usize;
    let mut index = 0usize;
    while index < urls.len() {
        let remaining = MAX_PROVIDER_TOTAL_BYTES.saturating_sub(total_bytes);
        anyhow::ensure!(
            remaining > 0,
            "rule-provider bodies exceed the {MAX_PROVIDER_TOTAL_BYTES} byte cap"
        );
        let max_per_fetch = remaining.clamp(1, crate::fetch::MAX_SUBSCRIPTION_BYTES);
        let chunk_size = (remaining / max_per_fetch).clamp(1, 6);
        let end = (index + chunk_size).min(urls.len());
        let chunk = &urls[index..end];
        let per_fetch = (remaining / chunk.len()).min(crate::fetch::MAX_SUBSCRIPTION_BYTES);
        let mut tasks = JoinSet::new();
        for (name, url) in chunk {
            let name = name.clone();
            let url = url.clone();
            let headers = headers.to_vec();
            let options = fetch_options.clone();
            tasks.spawn(async move {
                let result = crate::fetch::fetch_text_with_headers_public_bounded(
                    &url, &headers, per_fetch, &options,
                )
                .await;
                (name, result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let (name, result) = joined.context("provider fetch task failed")?;
            let body = result.with_context(|| format!("fetch rule-provider '{name}'"))?;
            total_bytes = total_bytes
                .checked_add(body.len())
                .context("rule-provider total size overflow")?;
            anyhow::ensure!(
                total_bytes <= MAX_PROVIDER_TOTAL_BYTES,
                "rule-provider bodies exceed the {MAX_PROVIDER_TOTAL_BYTES} byte cap"
            );
            out.insert(name, body);
        }
        index = end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geoip_cidr_expansion_respects_limit() {
        let mut ranges = CountryRanges::default();
        ranges.push(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)), 24);
        ranges.push(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 0)), 24);
        ranges.merge();
        let error = ranges
            .into_cidrs(1)
            .expect_err("second CIDR must exceed the limit");
        assert!(format!("{error}").contains("CIDR entry limit"), "{error}");
    }

    #[tokio::test]
    async fn geoip_fetch_is_gated_by_profile_network_switch() {
        let document: Value = serde_yaml_ng::from_str(concat!(
            "dns:\n",
            "  fallback-filter:\n",
            "    geoip: true\n",
            "geox-url:\n",
            "  mmdb: http://127.0.0.1:9/geoip.mmdb\n",
        ))
        .expect("yaml");
        let options = crate::fetch::FetchOptions::default();
        let tables = fetch_geoip_tables(&document, &BTreeMap::new(), &[], &options, false)
            .await
            .expect("gated geoip fetch");
        assert!(tables.is_empty());
    }
}

pub(crate) fn parse_rule_provider_payload(body: &str) -> Result<Vec<String>> {
    let first_content = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("");
    // Plain-text providers are one rule per line. Feeding them to the YAML parser first
    // folds newlines into spaces, turning the whole provider into one malformed line.
    let yaml_wrapped = first_content.starts_with("payload:")
        || first_content.starts_with('-')
        || first_content.starts_with('[')
        || first_content.starts_with('{');
    if !yaml_wrapped {
        let lines: Vec<String> = body
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        anyhow::ensure!(
            lines.len() <= MAX_RULE_SET_ENTRIES,
            "provider has {} entries, over the {MAX_RULE_SET_ENTRIES} entry limit",
            lines.len()
        );
        return Ok(lines);
    }
    reject_yaml_aliases(body)?;
    let value: Value = serde_yaml_ng::from_str(body).context("parse provider yaml")?;
    let lines: Vec<String> = match &value {
        Value::Mapping(map) => {
            let payload = map
                .get(Value::String("payload".to_owned()))
                .and_then(Value::as_sequence)
                .context("provider has no payload list")?;
            payload
                .iter()
                .filter_map(Value::as_str)
                .map(|line| line.trim().to_owned())
                .collect()
        }
        Value::Sequence(payload) => payload
            .iter()
            .filter_map(Value::as_str)
            .map(|line| line.trim().to_owned())
            .collect(),
        Value::String(text) => text.lines().map(|line| line.trim().to_owned()).collect(),
        _ => anyhow::bail!("provider payload has an unsupported shape"),
    };
    let lines: Vec<String> = lines
        .into_iter()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    anyhow::ensure!(
        lines.len() <= MAX_RULE_SET_ENTRIES,
        "provider has {} entries, over the {MAX_RULE_SET_ENTRIES} entry limit",
        lines.len()
    );
    Ok(lines)
}

fn geoip_countries(lines: &[String]) -> BTreeSet<String> {
    let regex = Regex::new(r"(?i)(?:^|[,(])(?:SRC-)?GEOIP,([A-Za-z0-9_-]+)")
        .expect("geoip extraction regex");
    let mut countries = BTreeSet::new();
    for line in lines {
        for captures in regex.captures_iter(line) {
            countries.insert(captures[1].to_ascii_lowercase());
        }
    }
    countries
}

fn push_geoip_code(codes: &mut Vec<String>, code: &str) {
    let code = code.to_ascii_lowercase();
    if !code.is_empty() && !codes.contains(&code) {
        codes.push(code);
    }
}

pub(super) fn geoip_codes(value: &serde_json::Value) -> Vec<String> {
    let mut codes = Vec::new();
    match value {
        serde_json::Value::String(code) => push_geoip_code(&mut codes, code),
        serde_json::Value::Array(items) => {
            for item in items {
                if let Some(code) = item.as_str() {
                    push_geoip_code(&mut codes, code);
                }
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["country", "registered_country"] {
                if let Some(code) = map
                    .get(key)
                    .and_then(|value| value.get("iso_code"))
                    .and_then(|value| value.as_str())
                {
                    push_geoip_code(&mut codes, code);
                }
            }
            if codes.is_empty()
                && let Some(code) = map.get("iso_code").and_then(|value| value.as_str())
            {
                push_geoip_code(&mut codes, code);
            }
        }
        _ => {}
    }
    codes
}

#[derive(Default)]
struct CountryRanges {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl CountryRanges {
    fn push(&mut self, ip: IpAddr, prefix: u8) {
        match ip {
            IpAddr::V4(address) => {
                let mask = mask_v4(prefix);
                let start = u32::from(address) & mask;
                self.v4.push((start, start | !mask));
            }
            IpAddr::V6(address) => {
                let mask = mask_v6(prefix);
                let start = u128::from(address) & mask;
                self.v6.push((start, start | !mask));
            }
        }
    }

    fn merge(&mut self) {
        merge_ranges_v4(&mut self.v4);
        merge_ranges_v6(&mut self.v6);
    }

    fn range_count(&self) -> usize {
        self.v4.len() + self.v6.len()
    }

    fn into_cidrs(self, limit: usize) -> Result<Vec<String>> {
        let mut out = Vec::new();
        ranges_to_cidrs_v4(&self.v4, &mut out, limit)?;
        ranges_to_cidrs_v6(&self.v6, &mut out, limit)?;
        Ok(out)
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

fn push_cidr(out: &mut Vec<String>, cidr: String, limit: usize) -> Result<()> {
    ensure_cidr_budget(out.len(), limit)?;
    out.push(cidr);
    Ok(())
}

fn ensure_cidr_budget(current: usize, limit: usize) -> Result<()> {
    if current >= limit {
        bail!("geoip database exceeds the {MAX_GEOIP_ENTRIES} CIDR entry limit");
    }
    Ok(())
}

fn ranges_to_cidrs_v4(ranges: &[(u32, u32)], out: &mut Vec<String>, limit: usize) -> Result<()> {
    for &(start, end) in ranges {
        let end = u64::from(end);
        let mut current = u64::from(start);
        while current <= end {
            let remaining = end - current + 1;
            let max_size = if current == 0 {
                1u64 << 32
            } else {
                current & current.wrapping_neg()
            };
            let mut size = max_size;
            while size > remaining {
                size >>= 1;
            }
            let prefix = 32 - size.trailing_zeros() as u8;
            push_cidr(
                out,
                format!("{}/{}", Ipv4Addr::from(current as u32), prefix),
                limit,
            )?;
            current += size;
        }
    }
    Ok(())
}

fn ranges_to_cidrs_v6(ranges: &[(u128, u128)], out: &mut Vec<String>, limit: usize) -> Result<()> {
    for &(start, end) in ranges {
        if start == 0 && end == u128::MAX {
            push_cidr(out, "::/0".to_owned(), limit)?;
            continue;
        }
        let mut current = start;
        loop {
            let remaining = end - current + 1;
            let max_size = if current == 0 {
                1u128 << 127
            } else {
                current & current.wrapping_neg()
            };
            let mut size = max_size;
            while size > remaining {
                size >>= 1;
            }
            let prefix = 128 - size.trailing_zeros() as u8;
            push_cidr(
                out,
                format!("{}/{}", Ipv6Addr::from(current), prefix),
                limit,
            )?;
            if size == remaining {
                break;
            }
            current += size;
        }
    }
    Ok(())
}

pub(super) async fn fetch_geoip_tables(
    document: &Value,
    rule_providers: &BTreeMap<String, RuleProvider>,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
    import_profile_network: bool,
) -> Result<BTreeMap<String, Vec<String>>> {
    if !import_profile_network {
        return Ok(BTreeMap::new());
    }
    let mut lines = Vec::new();
    if let Some(rules) = document.get("rules").and_then(Value::as_sequence) {
        lines.extend(rules.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    if let Some(sub_rules) = document.get("sub-rules").and_then(Value::as_mapping) {
        for value in sub_rules.values() {
            if let Some(rules) = value.as_sequence() {
                lines.extend(rules.iter().filter_map(Value::as_str).map(str::to_owned));
            }
        }
    }
    for provider in rule_providers.values() {
        lines.extend(provider.payload.iter().cloned());
    }
    let mut countries = geoip_countries(&lines);
    if let Some(dns) = document.get("dns")
        && dns
            .get("fallback-filter")
            .and_then(|filter| filter.get("geoip"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        let code = dns
            .get("fallback-filter")
            .and_then(|filter| filter.get("geoip-code"))
            .and_then(Value::as_str)
            .unwrap_or("cn");
        countries.insert(code.trim().to_ascii_lowercase());
    }
    if countries.is_empty() {
        return Ok(BTreeMap::new());
    }
    let url = document
        .get("geox-url")
        .and_then(|value| value.get("mmdb"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_GEOIP_MMDB_URL);
    let bytes = crate::fetch::fetch_geoip_bytes_public(url, headers, fetch_options)
        .await
        .context("fetch geoip database")?;
    extract_geoip_tables_from_mmdb(&bytes, &countries)
}

pub(crate) fn extract_geoip_tables_from_mmdb(
    bytes: &[u8],
    countries: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<String>>> {
    let reader = MmdbReader::from_source(bytes).context("parse geoip database")?;
    let mut tables: BTreeMap<String, CountryRanges> = countries
        .iter()
        .map(|country| (country.clone(), CountryRanges::default()))
        .collect();
    let mut total = 0usize;
    let mut scanned = 0usize;
    let started = Instant::now();
    for item in reader
        .networks(WithinOptions::default())
        .context("iterate geoip database")?
    {
        scanned += 1;
        anyhow::ensure!(
            scanned <= MAX_GEOIP_SCANNED_NETWORKS,
            "geoip database has more than {MAX_GEOIP_SCANNED_NETWORKS} networks"
        );
        if scanned.is_multiple_of(4096) {
            anyhow::ensure!(
                started.elapsed() < GEOIP_SCAN_TIMEOUT,
                "geoip database scan exceeded {GEOIP_SCAN_TIMEOUT:?}"
            );
        }
        let lookup = item.context("read geoip network")?;
        let network = lookup.network().context("read geoip network range")?;
        let value: serde_json::Value = lookup
            .decode()
            .context("decode geoip record")?
            .unwrap_or(serde_json::Value::Null);
        let ip = network.ip();
        let prefix = network.prefix();
        for code in geoip_codes(&value) {
            if let Some(ranges) = tables.get_mut(&code) {
                ranges.push(ip, prefix);
                total += 1;
                anyhow::ensure!(
                    total <= crate::routing::MAX_GEOIP_RAW_ENTRIES,
                    "geoip database has more than {} entries",
                    crate::routing::MAX_GEOIP_RAW_ENTRIES
                );
            }
        }
    }
    let mut merged_total = 0usize;
    let mut cidr_total = 0usize;
    let mut out = BTreeMap::new();
    for (country, mut ranges) in tables {
        ranges.merge();
        let count = ranges.range_count();
        if count == 0 {
            continue;
        }
        merged_total += count;
        anyhow::ensure!(
            merged_total <= MAX_GEOIP_ENTRIES,
            "geoip database has {merged_total} merged ranges, over the {MAX_GEOIP_ENTRIES} limit"
        );
        let remaining = MAX_GEOIP_ENTRIES.saturating_sub(cidr_total);
        let cidrs = ranges
            .into_cidrs(remaining)
            .with_context(|| format!("expand geoip country {country}"))?;
        cidr_total += cidrs.len();
        out.insert(country, cidrs);
    }
    Ok(out)
}
