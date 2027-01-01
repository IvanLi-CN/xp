//! Subscription and share-URI import (S4).
//!
//! Supported inputs: a Mihomo profile (inline `proxies:` and HTTP `proxy-providers:`,
//! with `proxy-groups:` expansion), a cluster projection, and `vless://`, `ss://`,
//! `hysteria2://` share links. Unsupported entries are reported, never silently dropped.

use crate::config::{
    DnsConfig, Endpoint, ProjectedVirtualLan, ProjectionQuota, ServerConfig, SnifferConfig,
    TransportConfig,
};
use crate::policy_groups::{ProxyGroup, is_reserved_target_name};
use crate::routing::{RoutingMode, RuleProvider};
use crate::subscription_util::{
    decode_userinfo, endpoint_id, host_port, percent_decode, require_uuid,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_yaml_ng::Value;
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

#[path = "subscription_providers.rs"]
pub(crate) mod subscription_providers;

use subscription_providers::{
    MAX_PROXY_ENTRIES, RESOLVE_TIMEOUT, fetch_geoip_tables, fetch_proxy_providers,
    fetch_rule_providers, reject_yaml_aliases,
};

#[path = "subscription_groups.rs"]
mod subscription_groups;

#[path = "subscription_network.rs"]
mod subscription_network;

use subscription_groups::profile_groups;
pub(crate) use subscription_groups::prune_config_dangling_dialer_endpoints;

/// The only SS2022 method the native data plane serves; every other one would import a
/// key the transport cannot derive a session from.
const SS2022_METHOD: &str = "2022-blake3-aes-128-gcm";

/// One import run.
#[derive(Debug)]
pub struct ImportReport {
    pub endpoints: Vec<Endpoint>,
    pub skipped: Vec<String>,
    /// Present when a Mihomo profile names `mode: rule|global|direct`.
    pub mode: Option<RoutingMode>,
    /// Present only when the body was a cluster projection.
    pub policy: Option<ProjectionPolicy>,
    /// Present when the body was a Mihomo profile: its ordered `rules:` lines, kept as
    /// subscription rules. Share links and projections carry no rules.
    pub rules: Option<Vec<String>>,
    /// Present when the body was a Mihomo profile with a `proxy-groups:` block.
    pub groups: Option<Vec<ProxyGroup>>,
    /// Present when the body was a Mihomo profile with `rule-providers:`.
    pub rule_providers: Option<BTreeMap<String, RuleProvider>>,
    /// Expanded GeoIP ranges for countries referenced by the profile's rules.
    pub geoip: Option<BTreeMap<String, Vec<String>>>,
    /// Present when the body was a Mihomo profile with `sub-rules:`.
    pub sub_rules: Option<BTreeMap<String, Vec<String>>>,
    /// Present when the body was a Mihomo profile with a `dns:` block.
    pub dns: Option<DnsConfig>,
    /// Present when the body was a Mihomo profile with a `sniffer:` block.
    pub sniffer: Option<SnifferConfig>,
}

/// Parses a Mihomo profile. `client_key` fills the REALITY client private key.
pub fn import_mihomo(text: &str, client_key: &str) -> Result<ImportReport> {
    reject_yaml_aliases(text)?;
    let document: Value = serde_yaml_ng::from_str(text).context("parse mihomo profile")?;
    ensure_proxy_entries(&document, &BTreeMap::new())?;
    Ok(import_mihomo_document(
        &document,
        client_key,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
    ))
}

/// Parses a Mihomo profile after fetching its HTTP providers and GeoIP database.
pub async fn import_mihomo_resolved(
    text: &str,
    client_key: &str,
    headers: &[(String, String)],
) -> Result<ImportReport> {
    import_mihomo_resolved_with_options(
        text,
        client_key,
        headers,
        &crate::fetch::FetchOptions::default(),
    )
    .await
}

/// Protected variant of [`import_mihomo_resolved`].
pub async fn import_mihomo_resolved_with_options(
    text: &str,
    client_key: &str,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
) -> Result<ImportReport> {
    reject_yaml_aliases(text)?;
    let document: Value = serde_yaml_ng::from_str(text).context("parse mihomo profile")?;
    resolve_mihomo_document(&document, client_key, headers, fetch_options).await
}

async fn resolve_mihomo_document(
    document: &Value,
    client_key: &str,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
) -> Result<ImportReport> {
    let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, async {
        let providers = fetch_proxy_providers(document, headers, fetch_options).await?;
        ensure_proxy_entries(document, &providers)?;
        let rule_providers = fetch_rule_providers(document, headers, fetch_options).await?;
        let geoip = fetch_geoip_tables(document, &rule_providers, headers, fetch_options).await?;
        Ok::<ImportReport, anyhow::Error>(import_mihomo_document(
            document,
            client_key,
            &providers,
            &rule_providers,
            &geoip,
        ))
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!("subscription provider resolution timed out after {RESOLVE_TIMEOUT:?}")
    })??;
    Ok(resolved)
}

fn ensure_proxy_entries(document: &Value, providers: &BTreeMap<String, Vec<Value>>) -> Result<()> {
    let main = document
        .get("proxies")
        .and_then(Value::as_sequence)
        .map_or(0, Vec::len);
    let provider: usize = providers.values().map(Vec::len).sum();
    let total = main
        .checked_add(provider)
        .context("proxy entry count overflow")?;
    anyhow::ensure!(
        total <= MAX_PROXY_ENTRIES,
        "subscription has {total} proxies, over the {MAX_PROXY_ENTRIES} limit"
    );
    Ok(())
}

fn import_mihomo_document(
    document: &Value,
    client_key: &str,
    providers: &BTreeMap<String, Vec<Value>>,
    rule_providers: &BTreeMap<String, RuleProvider>,
    geoip: &BTreeMap<String, Vec<String>>,
) -> ImportReport {
    let mut endpoints = Vec::new();
    let mut skipped = Vec::new();
    let proxies = match document.get("proxies") {
        None => &[][..],
        Some(value) => match value.as_sequence() {
            Some(sequence) => sequence.as_slice(),
            None => {
                skipped.push("proxies: not a list".into());
                &[]
            }
        },
    };
    let mut ordinal = 0usize;
    for proxy in proxies {
        match proxy_to_endpoint(proxy, client_key, ordinal) {
            Ok(endpoint) => endpoints.push(endpoint),
            Err(reason) => {
                let name = proxy
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>");
                skipped.push(format!("{name}: {reason}"));
            }
        }
        ordinal += 1;
    }
    for provider_proxies in providers.values() {
        for proxy in provider_proxies {
            match proxy_to_endpoint(proxy, client_key, ordinal) {
                Ok(endpoint) => endpoints.push(endpoint),
                Err(reason) => {
                    let name = proxy
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("<unnamed>");
                    skipped.push(format!("{name}: {reason}"));
                }
            }
            ordinal += 1;
        }
    }
    let rules = profile_rules(document, &mut skipped);
    let endpoint_names: BTreeSet<String> = endpoints
        .iter()
        .flat_map(|endpoint| [endpoint.name.clone(), endpoint.id.clone()])
        .collect();
    let mut groups = profile_groups(document, providers, &endpoint_names, &mut skipped);
    if let Some(groups) = groups.as_mut() {
        subscription_groups::prune_invalid_dialer_proxy_endpoints(
            &mut endpoints,
            groups,
            &mut skipped,
        );
    } else {
        let mut empty_groups = Vec::new();
        subscription_groups::prune_invalid_dialer_proxy_endpoints(
            &mut endpoints,
            &mut empty_groups,
            &mut skipped,
        );
    }
    let sub_rules = profile_sub_rules(document, &mut skipped);
    let mode = profile_mode(document, &mut skipped);
    let dns = subscription_network::profile_dns(document, &mut skipped);
    let sniffer = subscription_network::profile_sniffer(document, &mut skipped);
    ImportReport {
        endpoints,
        skipped,
        mode,
        policy: None,
        rules: Some(rules),
        groups,
        rule_providers: Some(rule_providers.clone()),
        geoip: Some(geoip.clone()),
        sub_rules,
        dns,
        sniffer,
    }
}

fn profile_sub_rules(
    document: &Value,
    skipped: &mut Vec<String>,
) -> Option<BTreeMap<String, Vec<String>>> {
    let value = document.get("sub-rules")?;
    let Some(map) = value.as_mapping() else {
        skipped.push("sub-rules: not a mapping".into());
        return Some(BTreeMap::new());
    };
    let mut sub_rules = BTreeMap::new();
    for (key, value) in map {
        let Some(name) = key.as_str() else {
            skipped.push("sub-rules: name is not a string".into());
            continue;
        };
        let Some(sequence) = value.as_sequence() else {
            skipped.push(format!("sub-rules.{name}: not a list"));
            continue;
        };
        let mut lines = Vec::new();
        for (index, item) in sequence.iter().enumerate() {
            match item.as_str() {
                Some(line) => lines.push(line.to_owned()),
                None => skipped.push(format!("sub-rules.{name}[{}]: not a string", index + 1)),
            }
        }
        sub_rules.insert(name.to_owned(), lines);
    }
    Some(sub_rules)
}

fn profile_rules(document: &Value, skipped: &mut Vec<String>) -> Vec<String> {
    let Some(value) = document.get("rules") else {
        return Vec::new();
    };
    let Some(sequence) = value.as_sequence() else {
        skipped.push("rules: not a list".into());
        return Vec::new();
    };
    let mut rules = Vec::new();
    for (index, item) in sequence.iter().enumerate() {
        match item.as_str() {
            Some(rule) => rules.push(rule.to_owned()),
            None => skipped.push(format!("rules[{}]: not a string", index + 1)),
        }
    }
    rules
}

/// Parses a fetched subscription body.
///
/// A body is either a Mihomo profile or newline-separated share links; a feed
/// that yields nothing supported is an error so a broken subscription cannot
/// replace the working set with an empty one.
pub fn import_text(text: &str, client_key: &str) -> Result<ImportReport> {
    let text = text.trim_start_matches('\u{feff}').trim();
    anyhow::ensure!(!text.is_empty(), "subscription body is empty");
    // A projection is authoritative, including when it names no endpoint at all, so it is
    // recognised before the feed shapes and never falls through to them.
    if is_projection_document(text) {
        return import_projection(text, client_key);
    }
    reject_yaml_aliases(text)?;
    if let Ok(document) = serde_yaml_ng::from_str::<Value>(text)
        && is_mihomo_document(&document)
    {
        return import_mihomo(text, client_key);
    }
    import_share_links(text, client_key)
}

/// Parses a fetched subscription body, resolving Mihomo HTTP proxy-providers first.
pub async fn import_text_resolved(
    text: &str,
    client_key: &str,
    headers: &[(String, String)],
) -> Result<ImportReport> {
    import_text_resolved_with_options(
        text,
        client_key,
        headers,
        &crate::fetch::FetchOptions::default(),
    )
    .await
}

/// Protected variant of [`import_text_resolved`].
pub async fn import_text_resolved_with_options(
    text: &str,
    client_key: &str,
    headers: &[(String, String)],
    fetch_options: &crate::fetch::FetchOptions,
) -> Result<ImportReport> {
    let text = text.trim_start_matches('\u{feff}').trim();
    anyhow::ensure!(!text.is_empty(), "subscription body is empty");
    if is_projection_document(text) {
        let mut report = import_projection(text, client_key)?;
        let dialable: Vec<Endpoint> = report
            .endpoints
            .iter()
            .filter(|ep| crate::config::validate_server(&ep.name, &ep.server).is_ok())
            .cloned()
            .collect();
        if !dialable.is_empty() && !fetch_options.skip_builtin_external_fetch {
            let (providers, geoip) = crate::projection_blueprint::resolve_blueprint_resources(
                &dialable,
                fetch_options,
                &mut report.skipped,
            )
            .await;
            report.rule_providers = providers;
            report.geoip = geoip;
        }
        return Ok(report);
    }
    reject_yaml_aliases(text)?;
    if let Ok(document) = serde_yaml_ng::from_str::<Value>(text)
        && is_mihomo_document(&document)
    {
        return resolve_mihomo_document(&document, client_key, headers, fetch_options).await;
    }
    import_share_links(text, client_key)
}

fn is_mihomo_document(document: &Value) -> bool {
    document.get("proxies").is_some()
        || document.get("proxy-providers").is_some()
        || document.get("proxy-groups").is_some()
}

fn profile_mode(document: &Value, skipped: &mut Vec<String>) -> Option<RoutingMode> {
    let value = document.get("mode")?;
    let Some(mode) = value.as_str() else {
        skipped.push("mode: not a string".into());
        return None;
    };
    match mode.to_ascii_lowercase().as_str() {
        "rule" => Some(RoutingMode::Rule),
        "global" => Some(RoutingMode::Global),
        "direct" => Some(RoutingMode::Direct),
        other => {
            skipped.push(format!("mode: unsupported mode '{other}'"));
            None
        }
    }
}

fn import_share_links(text: &str, client_key: &str) -> Result<ImportReport> {
    let mut endpoints = Vec::new();
    let mut skipped = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match import_uri_at(line, client_key, index) {
            Ok(endpoint) => endpoints.push(endpoint),
            // The line itself carries credentials (UUIDs, passwords), so it never goes back
            // through an API response: the position and the reason are enough to fix it.
            Err(error) => skipped.push(format!("line {}: {error}", index + 1)),
        }
    }
    Ok(ImportReport {
        endpoints,
        skipped,
        mode: None,
        policy: None,
        rules: None,
        groups: None,
        rule_providers: None,
        geoip: None,
        sub_rules: None,
        dns: None,
        sniffer: None,
    })
}

/// The policy block of a cluster projection (managed-client SPEC).
#[derive(Debug, Clone, Default)]
pub struct ProjectionPolicy {
    pub generation: String,
    pub interval_secs: Option<u64>,
    pub preferred_selected: String,
    pub quota: Option<ProjectionQuota>,
    pub virtual_lans: Option<Vec<ProjectedVirtualLan>>,
}

/// True when the body is the client projection rather than a feed or share links.
fn is_projection_document(text: &str) -> bool {
    if !text.starts_with('{') {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    value.get("schema_version").is_some() && value.get("endpoints").is_some()
}

#[derive(Debug, Deserialize)]
struct ProjectionDocument {
    schema_version: u32,
    #[serde(default)]
    generation: String,
    endpoints: Vec<ProjectionEndpoint>,
    #[serde(default)]
    policy: Option<ProjectionPolicyDocument>,
    #[serde(default)]
    quota: Option<ProjectionQuota>,
    #[serde(default)]
    virtual_lans: Option<Vec<ProjectedVirtualLan>>,
}

#[derive(Debug, Deserialize)]
struct ProjectionPolicyDocument {
    #[serde(default)]
    interval_secs: Option<u64>,
    #[serde(default)]
    preferred_selected: Option<String>,
    #[serde(default)]
    names: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct ProjectionEndpoint {
    id: String,
    name: String,
    #[serde(default)]
    node_id: Option<String>,
    #[serde(default)]
    node_name: Option<String>,
    #[serde(default)]
    region: Option<String>,
    address: String,
    transport: ProjectedTransport,
}

/// One endpoint as the cluster renders it. The REALITY private key stays local.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ProjectedTransport {
    Reality {
        server_name: String,
        server_public_key: String,
        short_id: String,
        #[serde(default = "default_reality_path")]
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
    /// An endpoint this client cannot dial; it is reported, never guessed at.
    Unsupported {
        #[serde(default)]
        reason: String,
    },
}

fn default_reality_path() -> String {
    "/".into()
}

/// Parses a cluster projection.
///
/// Unlike a feed, an empty endpoint list is the cluster's answer: it replaces the installed
/// set instead of being rejected as a broken body.
pub fn import_projection(text: &str, client_key: &str) -> Result<ImportReport> {
    let document: ProjectionDocument =
        serde_json::from_str(text).context("parse client projection")?;
    anyhow::ensure!(
        document.schema_version == 1,
        "unsupported projection schema_version {}",
        document.schema_version
    );
    let names = document
        .policy
        .as_ref()
        .map(|policy| policy.names.clone())
        .unwrap_or_default();
    let policy_named_ids: BTreeSet<String> = names.keys().cloned().collect();
    let mut endpoints = Vec::with_capacity(document.endpoints.len());
    let mut skipped = Vec::new();
    for entry in document.endpoints {
        let name = names
            .get(&entry.id)
            .cloned()
            .unwrap_or_else(|| entry.name.clone());
        match entry.into_endpoint(name, client_key) {
            Ok(endpoint) => endpoints.push(endpoint),
            Err(reason) => skipped.push(reason),
        }
    }
    crate::projection_blueprint::shorten_projection_default_names(
        &mut endpoints,
        &policy_named_ids,
    );
    let preferred = document
        .policy
        .as_ref()
        .and_then(|policy| policy.preferred_selected.clone())
        .unwrap_or_default();
    let policy = ProjectionPolicy {
        generation: document.generation,
        interval_secs: document
            .policy
            .as_ref()
            .and_then(|policy| policy.interval_secs),
        preferred_selected: preferred.clone(),
        quota: document.quota,
        virtual_lans: document.virtual_lans,
    };
    let (mode, rules, groups, rule_providers, geoip, sub_rules) = if endpoints.is_empty() {
        (
            None,
            Some(Vec::new()),
            Some(Vec::new()),
            Some(BTreeMap::new()),
            Some(BTreeMap::new()),
            Some(BTreeMap::new()),
        )
    } else {
        let preferred_ref = (!preferred.is_empty()).then_some(preferred.as_str());
        let (policy_endpoints, policy_groups) =
            crate::projection_blueprint::build_blueprint_policy(&endpoints, preferred_ref);
        endpoints = policy_endpoints;
        (
            Some(RoutingMode::Rule),
            Some(crate::projection_blueprint::blueprint_rules()),
            Some(policy_groups),
            None,
            None,
            Some(BTreeMap::new()),
        )
    };
    Ok(ImportReport {
        endpoints,
        skipped,
        mode,
        policy: Some(policy),
        rules,
        groups,
        rule_providers,
        geoip,
        sub_rules,
        dns: None,
        sniffer: None,
    })
}

impl ProjectionEndpoint {
    fn into_endpoint(self, name: String, client_key: &str) -> Result<Endpoint, String> {
        if self.id.trim().is_empty() {
            return Err(format!(
                "{name}: the cluster sent an endpoint without an id"
            ));
        }
        if name.trim().is_empty() {
            return Err("the cluster sent an endpoint without a name".into());
        }
        if is_reserved_target_name(&self.id) || is_reserved_target_name(&name) {
            let reserved = if is_reserved_target_name(&self.id) {
                &self.id
            } else {
                &name
            };
            return Err(format!(
                "{name}: endpoint uses reserved target name '{reserved}'"
            ));
        }
        let transport = match self.transport {
            ProjectedTransport::Unsupported { reason } => {
                let reason = if reason.is_empty() {
                    "not served by this client".to_string()
                } else {
                    reason
                };
                return Err(format!("{name}: {reason}"));
            }
            ProjectedTransport::Reality {
                server_name,
                server_public_key,
                short_id,
                path,
                uuid,
            } => {
                require_uuid(&uuid).map_err(|reason| format!("{name}: {reason}"))?;
                TransportConfig::Reality {
                    server_name,
                    server_public_key,
                    private_key: client_key.to_owned(),
                    short_id,
                    path,
                    uuid,
                }
            }
            ProjectedTransport::Ss2022 {
                server_psk,
                user_psk,
            } => TransportConfig::Ss2022 {
                server_psk,
                user_psk,
            },
            ProjectedTransport::Hysteria2 {
                server_name,
                auth,
                cert_pin_sha256,
                obfs_password,
                allow_insecure,
            } => TransportConfig::Hysteria2 {
                server_name,
                auth,
                cert_pin_sha256,
                obfs_password,
                allow_insecure,
            },
        };
        // Checked after the transport: an entry the node cannot serve is reported by its
        // reason, not by the address it never had.
        if self.address.is_empty() {
            return Err(format!("{name}: the cluster sent no address"));
        }
        Ok(Endpoint {
            id: self.id,
            name,
            node_id: self.node_id,
            node_name: self.node_name,
            region: self.region,
            server: ServerConfig {
                address: self.address,
                transport,
                dialer_proxy: None,
            },
        })
    }
}

fn proxy_to_endpoint(proxy: &Value, client_key: &str, ordinal: usize) -> Result<Endpoint, String> {
    let name = proxy
        .get("name")
        .and_then(Value::as_str)
        .ok_or("missing name")?
        .to_owned();
    if name.trim().is_empty() {
        return Err("name is empty".into());
    }
    if is_reserved_target_name(&name) {
        return Err(format!("name '{name}' is a reserved target"));
    }
    let dialer_proxy = proxy
        .get("dialer-proxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let kind = proxy
        .get("type")
        .and_then(Value::as_str)
        .ok_or("missing type")?;
    let host = proxy
        .get("server")
        .and_then(Value::as_str)
        .ok_or("missing server")?;
    let port = proxy
        .get("port")
        .and_then(Value::as_u64)
        .ok_or("missing port")?;
    let port = u16::try_from(port).map_err(|_| "port out of range")?;
    let address = host_port(host, port);
    let transport = match kind {
        "vless" => vless_transport(proxy, client_key)?,
        "ss" => ss_transport(proxy)?,
        "hysteria2" | "hy2" => {
            if dialer_proxy.is_some() {
                return Err("hysteria2 dialer-proxy chaining is not supported".into());
            }
            hysteria2_transport(proxy, host)?
        }
        other => return Err(format!("unsupported type {other}")),
    };
    let id = endpoint_id(&name, &address, ordinal);
    Ok(Endpoint {
        id,
        name,
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address,
            transport,
            dialer_proxy,
        },
    })
}

fn vless_transport(proxy: &Value, client_key: &str) -> Result<TransportConfig, String> {
    if proxy.get("tls").and_then(Value::as_bool) != Some(true) {
        return Err("vless without tls".into());
    }
    if proxy.get("flow").is_some() {
        return Err("vless flow is not supported".into());
    }
    let network = proxy
        .get("network")
        .and_then(Value::as_str)
        .unwrap_or("tcp");
    if network != "xhttp" {
        return Err(format!("vless network {network} is not supported"));
    }
    let reality = proxy
        .get("reality-opts")
        .ok_or("vless without reality-opts")?;
    let server_public_key = reality
        .get("public-key")
        .and_then(Value::as_str)
        .ok_or("missing public-key")?
        .to_owned();
    let short_id = reality
        .get("short-id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let server_name = proxy
        .get("servername")
        .or_else(|| proxy.get("sni"))
        .and_then(Value::as_str)
        .ok_or("missing servername")?
        .to_owned();
    let path = proxy
        .get("xhttp-opts")
        .and_then(|opts| opts.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_owned();
    let uuid = proxy
        .get("uuid")
        .and_then(Value::as_str)
        .ok_or("missing uuid")?
        .to_owned();
    require_uuid(&uuid)?;
    Ok(TransportConfig::Reality {
        server_name,
        server_public_key,
        private_key: client_key.to_owned(),
        short_id,
        path,
        uuid,
    })
}

fn ss_transport(proxy: &Value) -> Result<TransportConfig, String> {
    let method = proxy
        .get("cipher")
        .and_then(Value::as_str)
        .ok_or("missing cipher")?;
    if method != SS2022_METHOD {
        return Err(format!(
            "cipher {method} is not supported; {SS2022_METHOD} is the only one served"
        ));
    }
    let password = proxy
        .get("password")
        .and_then(Value::as_str)
        .ok_or("missing password")?;
    let (server_psk, user_psk) = password
        .split_once(':')
        .ok_or("ss2022 password must be server_psk:user_psk")?;
    Ok(TransportConfig::Ss2022 {
        server_psk: server_psk.to_owned(),
        user_psk: user_psk.to_owned(),
    })
}

fn hysteria2_transport(proxy: &Value, host: &str) -> Result<TransportConfig, String> {
    let auth = proxy
        .get("password")
        .and_then(Value::as_str)
        .ok_or("missing password")?
        .to_owned();
    let server_name = proxy
        .get("sni")
        .or_else(|| proxy.get("servername"))
        .and_then(Value::as_str)
        // A feed that omits SNI still names the host, and the QUIC handshake needs one.
        .unwrap_or(host)
        .to_owned();
    let allow_insecure = proxy
        .get("skip-cert-verify")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let obfs_password = proxy
        .get("obfs-password")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cert_pin_sha256 = proxy
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|pin| !pin.is_empty())
        .map(str::to_owned);
    Ok(TransportConfig::Hysteria2 {
        server_name,
        auth,
        cert_pin_sha256,
        obfs_password,
        allow_insecure,
    })
}

/// Parses one share URI pasted on its own.
pub fn import_uri(uri: &str, client_key: &str) -> Result<Endpoint> {
    import_uri_at(uri, client_key, 0)
}

/// Parses one share URI inside a list, where the position keeps two accounts that share
/// a name and an address apart.
fn import_uri_at(uri: &str, client_key: &str, ordinal: usize) -> Result<Endpoint> {
    let url = Url::parse(uri).context("parse share uri")?;
    let host = url.host_str().context("uri has no host")?.to_owned();
    let port = url.port().context("uri has no port")?;
    anyhow::ensure!(port != 0, "uri port is 0");
    let name = url
        .fragment()
        .map(percent_decode)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| host.clone());
    anyhow::ensure!(!name.trim().is_empty(), "uri name is empty");
    anyhow::ensure!(
        !is_reserved_target_name(&name),
        "uri name '{name}' is a reserved target"
    );
    let address = host_port(&host, port);
    // RFC 3986 queries treat `+` as a literal, unlike form encoding's `query_pairs`, which
    // would turn a path or password containing `+` into a space.
    let query: std::collections::HashMap<String, String> = url
        .query()
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect();
    let transport = match url.scheme() {
        "vless" => {
            let uuid = percent_decode(url.username());
            require_uuid(&uuid).map_err(anyhow::Error::msg)?;
            let server_name = query
                .get("sni")
                .or_else(|| query.get("host"))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("vless uri has no sni"))?;
            let public_key = query
                .get("pbk")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("vless uri has no pbk"))?;
            let short_id = query.get("sid").cloned().unwrap_or_default();
            let path = query.get("path").cloned().unwrap_or_else(|| "/".into());
            let kind = query.get("type").map(String::as_str).unwrap_or("tcp");
            anyhow::ensure!(kind == "xhttp", "vless uri type {kind} is not supported");
            anyhow::ensure!(!query.contains_key("flow"), "vless flow is not supported");
            TransportConfig::Reality {
                server_name,
                server_public_key: public_key,
                private_key: client_key.to_owned(),
                short_id,
                path,
                uuid,
            }
        }
        "ss" => {
            let decoded = decode_userinfo(url.username(), url.password())?;
            let (method, password) = decoded
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("ss uri has no method:password"))?;
            anyhow::ensure!(
                method == SS2022_METHOD,
                "ss cipher {method} is not supported; {SS2022_METHOD} is the only one served"
            );
            let (server_psk, user_psk) = password
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("ss2022 password must be server:user"))?;
            TransportConfig::Ss2022 {
                server_psk: server_psk.to_owned(),
                user_psk: user_psk.to_owned(),
            }
        }
        "hysteria2" | "hy2" => {
            // The panel emits `hysteria2://<user>%3A<password>@host`, so the pair arrives
            // inside the username component; a hand-written link keeps it in the password
            // slot instead. Both have to produce `user:password`, the only shape the server
            // accepts as a `userpass` credential.
            let user = percent_decode(url.username());
            let auth = match url.password() {
                Some(password) => format!("{user}:{}", percent_decode(password)),
                None => user,
            };
            let server_name = query
                .get("sni")
                .filter(|name| !name.is_empty())
                .cloned()
                // `host_str()` keeps the brackets of an IPv6 literal; rustls rejects that as a
                // server name, so the bare address becomes the SNI default while the address
                // field keeps the bracketed form.
                .unwrap_or_else(|| {
                    host.trim_start_matches('[')
                        .trim_end_matches(']')
                        .to_owned()
                });
            let allow_insecure = query
                .get("insecure")
                .map(|value| value == "1" || value == "true")
                .unwrap_or(false);
            let obfs_password = query.get("obfs-password").cloned();
            let cert_pin_sha256 = query
                .get("pinSHA256")
                .filter(|pin| !pin.is_empty())
                .cloned();
            TransportConfig::Hysteria2 {
                server_name,
                auth,
                cert_pin_sha256,
                obfs_password,
                allow_insecure,
            }
        }
        scheme => anyhow::bail!("unsupported scheme {scheme}"),
    };
    Ok(Endpoint {
        id: endpoint_id(&name, &address, ordinal),
        name,
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address,
            transport,
            dialer_proxy: None,
        },
    })
}

#[cfg(test)]
#[path = "subscription_tests.rs"]
mod tests;
