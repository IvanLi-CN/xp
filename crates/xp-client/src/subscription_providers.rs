//! HTTP provider and GeoIP resolution for Mihomo subscriptions.
//!
//! Kept beside `subscription.rs` so the importer stays inside the source budget. The
//! importer hands in the parsed YAML document and request headers; this module fetches
//! proxy providers, rule-provider payloads and the GeoIP database referenced by the rules.

use crate::routing::{RuleProvider, RuleProviderBehavior};
use anyhow::{Context, Result};
use maxminddb::{Reader as MmdbReader, WithinOptions};
use regex::Regex;
use serde_yaml_ng::Value;
use std::collections::{BTreeMap, BTreeSet};
use tokio::task::JoinSet;

const DEFAULT_GEOIP_MMDB_URL: &str =
    "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest/geoip.metadb";

pub(super) async fn fetch_proxy_providers(
    document: &Value,
    headers: &[(String, String)],
) -> Result<BTreeMap<String, Vec<Value>>> {
    let Some(providers) = document.get("proxy-providers").and_then(Value::as_mapping) else {
        return Ok(BTreeMap::new());
    };
    let mut resolved = BTreeMap::new();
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
        let body = crate::fetch::fetch_text_with_headers(url, headers)
            .await
            .with_context(|| format!("fetch proxy-provider '{name}'"))?;
        let provider: Value = serde_yaml_ng::from_str(&body)
            .with_context(|| format!("parse proxy-provider '{name}'"))?;
        let proxies = provider
            .get("proxies")
            .and_then(Value::as_sequence)
            .cloned()
            .unwrap_or_default();
        resolved.insert(name.to_owned(), proxies);
    }
    Ok(resolved)
}

pub(super) async fn fetch_rule_providers(
    document: &Value,
    headers: &[(String, String)],
) -> Result<BTreeMap<String, RuleProvider>> {
    let Some(providers) = document.get("rule-providers").and_then(Value::as_mapping) else {
        return Ok(BTreeMap::new());
    };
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
    let bodies = fetch_text_batch(urls, headers).await?;
    let mut resolved = BTreeMap::new();
    for (name, _, behavior) in specs {
        let body = bodies
            .get(&name)
            .with_context(|| format!("rule-provider '{name}' was not fetched"))?;
        let payload = parse_rule_provider_payload(body)
            .with_context(|| format!("parse rule-provider '{name}'"))?;
        resolved.insert(name, RuleProvider { behavior, payload });
    }
    Ok(resolved)
}

async fn fetch_text_batch(
    urls: Vec<(String, String)>,
    headers: &[(String, String)],
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for chunk in urls.chunks(6) {
        let mut tasks = JoinSet::new();
        for (name, url) in chunk {
            let name = name.clone();
            let url = url.clone();
            let headers = headers.to_vec();
            tasks.spawn(async move {
                let result = crate::fetch::fetch_text_with_headers(&url, &headers).await;
                (name, result)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let (name, result) = joined.context("provider fetch task failed")?;
            let body = result.with_context(|| format!("fetch rule-provider '{name}'"))?;
            out.insert(name, body);
        }
    }
    Ok(out)
}

pub(super) fn parse_rule_provider_payload(body: &str) -> Result<Vec<String>> {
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
        return Ok(body
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect());
    }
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
    Ok(lines
        .into_iter()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect())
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

pub(super) async fn fetch_geoip_tables(
    document: &Value,
    rule_providers: &BTreeMap<String, RuleProvider>,
    headers: &[(String, String)],
) -> Result<BTreeMap<String, Vec<String>>> {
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
    let countries = geoip_countries(&lines);
    if countries.is_empty() {
        return Ok(BTreeMap::new());
    }
    let url = document
        .get("geox-url")
        .and_then(|value| value.get("mmdb"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_GEOIP_MMDB_URL);
    let bytes = crate::fetch::fetch_geoip_bytes(url, headers)
        .await
        .context("fetch geoip database")?;
    let reader = MmdbReader::from_source(bytes).context("parse geoip database")?;
    let mut tables: BTreeMap<String, Vec<String>> = countries
        .into_iter()
        .map(|country| (country, Vec::new()))
        .collect();
    let mut total = 0usize;
    for item in reader
        .networks(WithinOptions::default())
        .context("iterate geoip database")?
    {
        let lookup = item.context("read geoip network")?;
        let network = lookup.network().context("read geoip network range")?;
        let value: serde_json::Value = lookup
            .decode()
            .context("decode geoip record")?
            .unwrap_or(serde_json::Value::Null);
        let codes: Vec<String> = match value {
            serde_json::Value::String(code) => vec![code.to_ascii_lowercase()],
            serde_json::Value::Array(items) => items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|code| code.to_ascii_lowercase())
                .collect(),
            _ => Vec::new(),
        };
        for code in codes {
            if let Some(cidrs) = tables.get_mut(&code) {
                cidrs.push(network.to_string());
                total += 1;
                anyhow::ensure!(
                    total <= crate::routing::MAX_GEOIP_RAW_ENTRIES,
                    "geoip database has more than {} entries",
                    crate::routing::MAX_GEOIP_RAW_ENTRIES
                );
            }
        }
    }
    for (country, cidrs) in &tables {
        anyhow::ensure!(
            !cidrs.is_empty(),
            "GEOIP country '{country}' is not present in the database"
        );
    }
    Ok(tables)
}
