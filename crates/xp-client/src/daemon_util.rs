//! Configuration redaction and restart-required helpers used by the daemon API.

use crate::config::{ClientConfig, Endpoint, ProjectionState, TransportConfig, validate_server};
use crate::ingress_config::{LocalInboundConfig, LocalInboundTarget};
use crate::policy_groups::{GroupType, ProxyGroup};
use crate::routing::{RoutingMode, RuleProvider, RuleProviderBehavior};
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Marker `redact` writes. A document carrying it back is refused, not written.
pub(crate) const REDACTED: &str = "***";

pub(crate) fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if matches!(
                    key.as_str(),
                    "uuid"
                        | "private_key"
                        | "server_public_key"
                        | "server_psk"
                        | "user_psk"
                        | "auth"
                        | "obfs_password"
                        | "reality_private_key"
                        | "vlan_peer_private_key"
                        | "token"
                ) {
                    *item = json!(REDACTED);
                } else {
                    redact(item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

/// Refuses a document that hands the redaction marker back: writing it would replace the
/// real credential with the placeholder.
pub(crate) fn reject_redacted(value: &Value) -> Result<()> {
    fn find(value: &Value, path: &mut Vec<String>) -> Option<String> {
        match value {
            Value::Object(map) => map.iter().find_map(|(key, item)| {
                path.push(key.clone());
                let found = find(item, path);
                path.pop();
                found
            }),
            Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
                path.push(index.to_string());
                let found = find(item, path);
                path.pop();
                found
            }),
            Value::String(text) if text == REDACTED => Some(path.join(".")),
            _ => None,
        }
    }
    match find(value, &mut Vec::new()) {
        Some(path) => anyhow::bail!(
            "{path} still holds the {REDACTED} placeholder; send the real value or omit it"
        ),
        None => Ok(()),
    }
}

/// Fields the core reads once at start. Changing them needs a restart of this process,
/// which an API handler cannot perform on itself, so the reply names them instead of
/// claiming they took effect.
pub(crate) fn restart_required(previous: &ClientConfig, next: &ClientConfig) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if previous.tun.name != next.tun.name || previous.tun.mtu != next.tun.mtu {
        fields.push("tun");
    }
    if previous.limits.max_connections != next.limits.max_connections
        || previous.limits.tcp_buffer_kib != next.limits.tcp_buffer_kib
    {
        fields.push("limits");
    }
    if previous.dns.upstream != next.dns.upstream
        || previous.dns.cache_entries != next.dns.cache_entries
    {
        fields.push("dns");
    }
    if previous.wan_iface != next.wan_iface {
        fields.push("wan_iface");
    }
    fields
}

/// Keeps group selections and member references attached to endpoints whose ids change on a
/// feed refresh. Names and addresses identify the same exit; a vanished endpoint is dropped from
/// selections so the group falls back to its default instead of failing validation.
pub(crate) fn remap_endpoint_references(config: &mut ClientConfig, old_endpoints: &[Endpoint]) {
    let old_by_id: BTreeMap<String, (String, String)> = old_endpoints
        .iter()
        .map(|endpoint| {
            (
                endpoint.id.clone(),
                (endpoint.name.clone(), endpoint.server.address.clone()),
            )
        })
        .collect();
    let mut old_by_name: BTreeMap<String, (String, (String, String))> = BTreeMap::new();
    for endpoint in old_endpoints {
        let key = (endpoint.name.clone(), endpoint.server.address.clone());
        old_by_name
            .entry(endpoint.name.clone())
            .or_insert((endpoint.id.clone(), key));
    }
    let mut new_by_key = BTreeMap::new();
    let mut new_by_name = BTreeMap::new();
    let mut new_ids = BTreeSet::new();
    let mut new_names = BTreeMap::new();
    let new_groups: BTreeSet<String> = config
        .routing
        .proxy_groups
        .iter()
        .map(|group| group.name.clone())
        .collect();
    for endpoint in &config.endpoints {
        new_by_key
            .entry((endpoint.name.clone(), endpoint.server.address.clone()))
            .or_insert_with(|| endpoint.id.clone());
        // Match `endpoint_index`: duplicate display names resolve to the first endpoint.
        new_by_name
            .entry(endpoint.name.clone())
            .or_insert_with(|| endpoint.id.clone());
        new_ids.insert(endpoint.id.clone());
        new_names.insert(endpoint.id.clone(), endpoint.name.clone());
    }
    let map = |value: &str| -> Option<String> {
        if new_ids.contains(value) {
            return Some(value.to_owned());
        }
        if new_groups.contains(value) {
            return Some(value.to_owned());
        }
        if let Some(key) = old_by_id.get(value) {
            if let Some(id) = new_by_key.get(key) {
                return Some(id.clone());
            }
            if old_by_name.get(&key.0).map(|(_, k)| k) == Some(key)
                && let Some(id) = new_by_name.get(&key.0)
            {
                return Some(id.clone());
            }
            return None;
        }
        if let Some((old_id, old_key)) = old_by_name.get(value) {
            if new_ids.contains(old_id) {
                return Some(old_id.clone());
            }
            return new_by_key
                .get(old_key)
                .cloned()
                .or_else(|| new_by_name.get(value).cloned());
        }
        if let Some(id) = new_by_name.get(value) {
            return Some(id.clone());
        }
        // Not an endpoint id in either document: a group name, DIRECT, REJECT, etc.
        Some(value.to_owned())
    };
    if !config.selected.is_empty() {
        config.selected = if new_ids.contains(&config.selected) {
            config.selected.clone()
        } else {
            map(&config.selected)
                .filter(|id| new_ids.contains(id))
                .unwrap_or_default()
        };
    }
    if let Some(projection) = &mut config.projection
        && !projection.preferred_selected.is_empty()
    {
        projection.preferred_selected = map(&projection.preferred_selected).unwrap_or_default();
    }
    config.routing.group_selections.retain(|_, value| {
        if let Some(mapped) = map(value) {
            *value = mapped;
            true
        } else {
            false
        }
    });
    config.routing.group_locks.retain(|_, value| {
        if let Some(mapped) = map(value) {
            *value = mapped;
            true
        } else {
            false
        }
    });
    for group in &mut config.routing.proxy_groups {
        group.proxies = std::mem::take(&mut group.proxies)
            .into_iter()
            .filter_map(|member| map(&member))
            .collect();
        group.default_selected = group.default_selected.take().and_then(|value| map(&value));
    }
    for endpoint in &mut config.endpoints {
        if let Some(dp) = endpoint.server.dialer_proxy.as_deref()
            && let Some(mapped) = map(dp)
        {
            endpoint.server.dialer_proxy = Some(mapped);
        }
    }
    config.routing.rules = remap_local_rule_targets(
        std::mem::take(&mut config.routing.rules),
        &old_by_id,
        &old_by_name,
        &new_ids,
        &map,
    );
    if let Some(ingress) = &mut config.ingress {
        remap_local_inbound_targets(&mut ingress.local_inbounds, &new_ids, &new_names, &map);
    }
}

fn remap_local_inbound_targets(
    entries: &mut Vec<LocalInboundConfig>,
    new_ids: &BTreeSet<String>,
    new_names: &BTreeMap<String, String>,
    map: &impl Fn(&str) -> Option<String>,
) {
    let mut dedup: BTreeMap<String, LocalInboundConfig> = BTreeMap::new();
    for mut entry in std::mem::take(entries) {
        if let LocalInboundTarget::AccessPoint { endpoint_id, name } = &mut entry.target {
            let mapped = if new_ids.contains(endpoint_id.as_str()) {
                Some(endpoint_id.clone())
            } else {
                map(endpoint_id)
                    .filter(|id| new_ids.contains(id))
                    .or_else(|| map(name).filter(|id| new_ids.contains(id)))
            };
            if let Some(new_id) = mapped {
                if let Some(new_name) = new_names.get(&new_id) {
                    *name = new_name.clone();
                }
                *endpoint_id = new_id;
            }
        }
        let key = entry.key();
        match dedup.get_mut(&key) {
            Some(existing) => {
                existing.enabled |= entry.enabled;
                if existing.port.is_none() {
                    existing.port = entry.port;
                }
            }
            None => {
                dedup.insert(key, entry);
            }
        }
    }
    *entries = dedup.into_values().collect();
}

fn remap_local_rule_targets(
    rules: Vec<String>,
    old_by_id: &BTreeMap<String, (String, String)>,
    old_by_name: &BTreeMap<String, (String, (String, String))>,
    new_ids: &BTreeSet<String>,
    map: &impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let is_endpoint = |value: &str| {
        old_by_id.contains_key(value) || old_by_name.contains_key(value) || new_ids.contains(value)
    };
    let remap = |value: &str| -> Option<String> {
        if !is_endpoint(value) {
            return None;
        }
        Some(map(value).unwrap_or_else(|| "REJECT".to_owned()))
    };
    rules
        .into_iter()
        .map(|line| remap_local_rule_line(&line, &remap))
        .collect()
}

fn remap_local_rule_line(line: &str, remap: &impl Fn(&str) -> Option<String>) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return line.to_owned();
    }
    if let Some(rest) = domain_regex_rest(trimmed) {
        if let Some((regex, target)) = rest.rsplit_once(',') {
            let target = target.trim();
            if let Some(new_target) = remap(target) {
                return format!("DOMAIN-REGEX,{},{new_target}", regex.trim());
            }
        }
        return trimmed.to_owned();
    }
    let fields = split_top_level_fields(trimmed);
    if fields
        .first()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("MATCH"))
    {
        if let Some(target) = fields.get(1).map(|value| value.trim())
            && let Some(new_target) = remap(target)
        {
            return format!("MATCH,{new_target}");
        }
        return trimmed.to_owned();
    }
    if fields.len() >= 3 {
        let target = fields[2].trim();
        if let Some(new_target) = remap(target) {
            let mut rebuilt = Vec::with_capacity(fields.len());
            for (index, field) in fields.iter().enumerate() {
                if index == 2 {
                    rebuilt.push(new_target.clone());
                } else {
                    rebuilt.push((*field).trim().to_owned());
                }
            }
            return rebuilt.join(",");
        }
    }
    trimmed.to_owned()
}

fn domain_regex_rest(line: &str) -> Option<&str> {
    let prefix = line.get(..12)?;
    (prefix.eq_ignore_ascii_case("DOMAIN-REGEX") && line.as_bytes().get(12) == Some(&b','))
        .then(|| &line[13..])
}

fn split_top_level_fields(line: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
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

/// True when the persisted selection is still present in `endpoints`, either by id or by
/// the name+address identity used to remap ids across feed refreshes.
pub(crate) fn selected_endpoint_survives(config: &ClientConfig, endpoints: &[Endpoint]) -> bool {
    if config.selected.is_empty() {
        return true;
    }
    let old = config
        .endpoints
        .iter()
        .find(|endpoint| endpoint.id == config.selected);
    endpoints.iter().any(|endpoint| {
        endpoint.id == config.selected
            || old.is_some_and(|old| {
                endpoint.name == old.name && endpoint.server.address == old.server.address
            })
    })
}

/// Drops policy groups left without members after endpoint references vanish, and removes
/// references to those groups so an emptied endpoint set can still be persisted and stop the
/// core instead of failing validation on a dangling group.
pub(crate) fn prune_empty_groups(config: &mut ClientConfig) {
    loop {
        let mut empty = BTreeSet::new();
        let mut fail_closed = BTreeSet::new();
        for group in &config.routing.proxy_groups {
            if group.proxies.is_empty() {
                if crate::routing::local_rules_reference_group(&config.routing.rules, &group.name) {
                    fail_closed.insert(group.name.clone());
                } else {
                    empty.insert(group.name.clone());
                }
            }
        }
        for group in &mut config.routing.proxy_groups {
            if fail_closed.contains(&group.name) {
                group.proxies = vec!["REJECT".to_owned()];
                group.default_selected = None;
            }
        }
        config
            .routing
            .group_selections
            .retain(|name, _| !fail_closed.contains(name));
        config
            .routing
            .group_locks
            .retain(|name, _| !fail_closed.contains(name));
        if !empty.is_empty() {
            config
                .routing
                .proxy_groups
                .retain(|group| !empty.contains(&group.name));
            config
                .routing
                .group_selections
                .retain(|name, value| !empty.contains(name) && !empty.contains(value));
            config
                .routing
                .group_locks
                .retain(|name, value| !empty.contains(name) && !empty.contains(value));
            for group in &mut config.routing.proxy_groups {
                group.proxies.retain(|member| !empty.contains(member));
                if group
                    .default_selected
                    .as_deref()
                    .is_some_and(|member| empty.contains(member))
                {
                    group.default_selected = None;
                }
            }
        }
        let dropped_refs = crate::subscription::prune_config_dangling_dialer_endpoints(config);
        if !dropped_refs.is_empty() {
            let remap = |target: &str| dropped_refs.contains(target).then(|| "REJECT".to_owned());
            config.routing.rules = std::mem::take(&mut config.routing.rules)
                .into_iter()
                .map(|line| remap_local_rule_line(&line, &remap))
                .collect();
        }
        if empty.is_empty() && dropped_refs.is_empty() {
            break;
        }
    }
}

/// Drops persisted manual selections whose group or member disappeared after a feed or
/// projection replacement. Group definitions are authoritative; a stale selection must not
/// make the whole configuration fail validation.
pub(crate) fn prune_invalid_group_selections(config: &mut ClientConfig) {
    let mut endpoint_ids = BTreeMap::new();
    for endpoint in &config.endpoints {
        endpoint_ids.insert(endpoint.id.clone(), endpoint.id.clone());
        endpoint_ids
            .entry(endpoint.name.clone())
            .or_insert_with(|| endpoint.id.clone());
    }
    let endpoint_id_set: BTreeSet<String> = config
        .endpoints
        .iter()
        .map(|endpoint| endpoint.id.clone())
        .collect();
    let group_names: BTreeSet<String> = config
        .routing
        .proxy_groups
        .iter()
        .map(|group| group.name.clone())
        .collect();
    let group_members: BTreeMap<String, Vec<String>> = config
        .routing
        .proxy_groups
        .iter()
        .map(|group| (group.name.clone(), group.proxies.clone()))
        .collect();
    let legacy_proxy = config.endpoints.is_empty()
        && (config.server.is_some() || config.routing.proxy_groups.is_empty());
    let normalize = |value: &str| -> String {
        endpoint_ids
            .get(value)
            .cloned()
            .unwrap_or_else(|| value.to_owned())
    };
    let canonical_builtin = |value: &str| -> Option<&'static str> {
        match value.trim().to_ascii_uppercase().as_str() {
            "DIRECT" => Some("DIRECT"),
            "REJECT" | "REJECT-DROP" => Some("REJECT"),
            "PROXY" => Some("PROXY"),
            _ => None,
        }
    };
    let builtin_matches = |left: &str, right: &str| {
        canonical_builtin(left).is_some() && canonical_builtin(left) == canonical_builtin(right)
    };
    config.routing.group_selections.retain(|name, value| {
        if name == "GLOBAL" {
            let normalized = normalize(value);
            return endpoint_id_set.contains(&normalized)
                || group_names.contains(value)
                || matches!(
                    value.trim().to_ascii_uppercase().as_str(),
                    "DIRECT" | "REJECT" | "REJECT-DROP"
                )
                || (legacy_proxy && value.trim().eq_ignore_ascii_case("PROXY"));
        }
        group_members.get(name).is_some_and(|members| {
            let normalized = normalize(value);
            members
                .iter()
                .any(|member| normalize(member) == normalized || builtin_matches(member, value))
        })
    });
    let dynamic_groups: BTreeMap<String, Vec<String>> = config
        .routing
        .proxy_groups
        .iter()
        .filter(|group| {
            matches!(
                group.kind,
                GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance
            )
        })
        .map(|group| (group.name.clone(), group.proxies.clone()))
        .collect();
    config.routing.group_locks.retain(|name, value| {
        dynamic_groups.get(name).is_some_and(|members| {
            let normalized = normalize(value);
            members
                .iter()
                .any(|member| normalize(member) == normalized || builtin_matches(member, value))
        })
    });
}

/// Creates the TUN device the core will inherit.
#[cfg(target_os = "linux")]
pub(crate) fn create_tun(config: &ClientConfig) -> Result<std::os::fd::OwnedFd> {
    // The interface carries no kernel address on purpose: the resolver VIP must be forwarded
    // into the stack, and a local address would make the kernel deliver those packets to
    // itself. The packaging routes the VIP to this device instead.
    crate::packet_io::linux::create(&config.tun.name, config.tun.mtu)
        .with_context(|| format!("create tun {}", config.tun.name))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn create_tun(_config: &ClientConfig) -> Result<std::os::fd::OwnedFd> {
    anyhow::bail!("the daemon role requires Linux")
}

/// Drops the entries the configured dial options cannot carry, so one unsupported entry
/// does not take a whole feed down with it.
pub(crate) fn usable_endpoints(
    _config: &ClientConfig,
    endpoints: Vec<Endpoint>,
) -> (Vec<Endpoint>, Vec<String>) {
    let mut kept = Vec::with_capacity(endpoints.len());
    let mut skipped = Vec::new();
    for endpoint in endpoints {
        if let Err(error) = validate_server(&endpoint.name, &endpoint.server) {
            // An entry the core would refuse must not be persisted: the next start would fail
            // its whole document and leave the device without a tunnel or an API.
            skipped.push(format!("{}: {error:#}", endpoint.name));
        } else {
            kept.push(endpoint);
        }
    }
    (kept, skipped)
}

/// Per-response CSP nonce: 128 bits from the kernel, falling back to the clock if
/// `/dev/urandom` cannot be read.
pub(crate) fn csp_nonce() -> String {
    use std::io::Read;
    let mut raw = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom")
        && file.read_exact(&mut raw).is_ok()
    {
        return hex::encode(raw);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    raw.copy_from_slice(&nanos.to_le_bytes());
    hex::encode(raw)
}

/// Replaces subscription rules only when the imported source carries them. A share link is
/// an endpoint import, not a replacement of the active Mihomo feed's policy.
pub(crate) fn replace_subscription_rules(config: &mut ClientConfig, rules: Option<Vec<String>>) {
    if let Some(rules) = rules {
        config.routing.subscription_rules = rules;
    }
}

/// Builds protected `FetchOptions` matching the node's `wan_iface` and bootstrap DNS.
pub(crate) fn fetch_options_for_config(config: &ClientConfig) -> crate::fetch::FetchOptions {
    let protector = config.wan_iface.as_deref().and_then(|iface| {
        xp_transport::InterfaceSocketProtector::new(iface)
            .ok()
            .map(|p| Arc::new(p) as Arc<dyn xp_transport::SocketProtector>)
    });
    crate::fetch::FetchOptions {
        protector,
        dns_upstream: config.dns.effective_bootstrap_addr().ok(),
        skip_builtin_external_fetch: false,
    }
}

/// Keeps local rules valid when a refresh or projection withdrawal drops groups, rule
/// providers, or GeoIP tables those local rules reference.
pub(crate) fn preserve_local_rule_dependencies(
    config: &mut ClientConfig,
    previous_groups: &[ProxyGroup],
    previous_providers: &BTreeMap<String, RuleProvider>,
    previous_geoip: &BTreeMap<String, Vec<String>>,
    incoming_endpoints: &[Endpoint],
) {
    let live_groups: BTreeSet<String> = config
        .routing
        .proxy_groups
        .iter()
        .map(|g| g.name.clone())
        .collect();
    let mut live_endpoint_refs: BTreeSet<&str> = BTreeSet::new();
    for endpoint in incoming_endpoints {
        live_endpoint_refs.insert(endpoint.id.as_str());
        live_endpoint_refs.insert(endpoint.name.as_str());
    }
    let mut missing_groups = BTreeSet::new();
    for group in previous_groups {
        if !live_groups.contains(&group.name)
            && !live_endpoint_refs.contains(group.name.as_str())
            && crate::routing::local_rules_reference_group(&config.routing.rules, &group.name)
        {
            missing_groups.insert(group.name.clone());
        }
    }
    for name in missing_groups {
        config.routing.group_selections.remove(&name);
        config.routing.group_locks.remove(&name);
        config.routing.proxy_groups.push(ProxyGroup {
            name,
            kind: GroupType::Select,
            proxies: vec!["REJECT".to_owned()],
            url: None,
            interval: None,
            tolerance: None,
            timeout: None,
            default_selected: None,
            strategy: None,
            lazy: true,
            max_failed_times: None,
            hidden: true,
            disable_udp: false,
        });
    }
    let mut rule_sets = BTreeSet::new();
    let mut geoip_codes = BTreeSet::new();
    for line in &config.routing.rules {
        collect_local_matcher_deps(line, &mut rule_sets, &mut geoip_codes);
    }
    for name in rule_sets {
        if !config.routing.rule_providers.contains_key(&name)
            && previous_providers.contains_key(&name)
        {
            config.routing.rule_providers.insert(
                name,
                RuleProvider {
                    behavior: RuleProviderBehavior::Classical,
                    payload: Vec::new(),
                },
            );
        }
    }
    let mut live_geoip: BTreeSet<String> = config
        .routing
        .geoip
        .keys()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    let prev_geoip: BTreeSet<String> = previous_geoip
        .keys()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    for code in geoip_codes {
        if !live_geoip.contains(&code) && prev_geoip.contains(&code) {
            config.routing.geoip.insert(code.clone(), Vec::new());
            live_geoip.insert(code);
        }
    }
}

fn collect_local_matcher_deps(
    raw: &str,
    rule_sets: &mut BTreeSet<String>,
    geoip_codes: &mut BTreeSet<String>,
) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return;
    }
    let fields = split_top_level_fields(trimmed);
    let Some(kind) = fields.first() else {
        return;
    };
    let kind_upper = kind.to_ascii_uppercase();
    match kind_upper.as_str() {
        "RULE-SET" => {
            if let Some(name) = fields.get(1).map(|v| v.trim()).filter(|v| !v.is_empty()) {
                rule_sets.insert(name.to_owned());
            }
        }
        "GEOIP" | "SRC-GEOIP" => {
            if let Some(code) = fields.get(1).map(|v| v.trim()).filter(|v| !v.is_empty()) {
                geoip_codes.insert(code.to_ascii_lowercase());
            }
        }
        "AND" | "OR" | "NOT" => {
            if let Some(expr) = fields.get(1) {
                let inner = expr
                    .trim()
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(expr.trim());
                for part in split_top_level_fields(inner) {
                    let sub = part
                        .trim()
                        .strip_prefix('(')
                        .and_then(|s| s.strip_suffix(')'))
                        .unwrap_or(part.trim());
                    collect_local_matcher_deps(sub, rule_sets, geoip_codes);
                }
            }
        }
        _ => {}
    }
}

/// Applies an imported subscription or `/xp-client` projection report onto `config` with
/// consistent mode preservation, blueprint cleanup on feed switches, and local-rule safety.
pub(crate) fn apply_imported_report(
    config: &mut ClientConfig,
    report: crate::subscription::ImportReport,
) -> (Vec<Endpoint>, Vec<String>) {
    let was_projection = config.projection.is_some();
    let prev_endpoints_empty = config.endpoints.is_empty();
    let prev_groups = config.routing.proxy_groups.clone();
    let prev_providers = config.routing.rule_providers.clone();
    let prev_geoip = config.routing.geoip.clone();
    let crate::subscription::ImportReport {
        endpoints,
        skipped,
        mode,
        policy,
        rules,
        groups,
        rule_providers,
        geoip,
        sub_rules,
    } = report;
    let is_projection = policy.is_some();
    config.projection = policy.map(|p| ProjectionState {
        generation: p.generation,
        interval_secs: p.interval_secs,
        preferred_selected: p.preferred_selected,
        quota: p.quota,
        virtual_lans: p.virtual_lans,
    });
    if is_projection {
        if (!was_projection || (prev_endpoints_empty && config.routing.mode != RoutingMode::Direct))
            && let Some(mode) = mode
        {
            config.routing.mode = mode;
        }
        replace_subscription_rules(config, rules);
        if let Some(groups) = groups {
            let names: BTreeSet<&str> = groups.iter().map(|g| g.name.as_str()).collect();
            let dynamic_names: BTreeSet<&str> = groups
                .iter()
                .filter(|g| {
                    matches!(
                        g.kind,
                        GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance
                    )
                })
                .map(|g| g.name.as_str())
                .collect();
            config
                .routing
                .group_selections
                .retain(|name, _| name == "GLOBAL" || names.contains(name.as_str()));
            config
                .routing
                .group_locks
                .retain(|name, _| dynamic_names.contains(name.as_str()));
            config.routing.proxy_groups = groups;
        }
        if let Some(providers) = rule_providers {
            if was_projection && !providers.is_empty() {
                crate::projection_blueprint::merge_projection_rule_providers(
                    &mut config.routing.rule_providers,
                    providers,
                );
            } else {
                config.routing.rule_providers = providers;
            }
        } else if !was_projection {
            config.routing.rule_providers.clear();
        }
        if let Some(geoip) = geoip {
            config.routing.geoip = geoip;
        } else if !was_projection {
            config.routing.geoip.clear();
        }
        if let Some(sub_rules) = sub_rules {
            config.routing.sub_rules = sub_rules;
        }
        let direct_only: Vec<Endpoint> = endpoints
            .into_iter()
            .filter(|ep| ep.server.dialer_proxy.is_none())
            .collect();
        let (mut usable, pre_dropped) = usable_endpoints(config, direct_only);
        crate::projection_blueprint::sync_projection_blueprint(config, &mut usable);
        preserve_local_rule_dependencies(
            config,
            &prev_groups,
            &prev_providers,
            &prev_geoip,
            &usable,
        );
        return (usable, [skipped, pre_dropped].concat());
    }
    if let Some(rules) = rules {
        config.routing.subscription_rules = rules;
    } else if was_projection {
        config.routing.subscription_rules.clear();
    }
    if let Some(groups) = groups {
        let names: BTreeSet<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        let dynamic_names: BTreeSet<&str> = groups
            .iter()
            .filter(|g| {
                matches!(
                    g.kind,
                    GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance
                )
            })
            .map(|g| g.name.as_str())
            .collect();
        config
            .routing
            .group_selections
            .retain(|name, _| name == "GLOBAL" || names.contains(name.as_str()));
        config
            .routing
            .group_locks
            .retain(|name, _| dynamic_names.contains(name.as_str()));
        config.routing.proxy_groups = groups;
    } else if was_projection {
        config
            .routing
            .group_selections
            .retain(|name, _| name == "GLOBAL");
        config.routing.group_locks.clear();
        config.routing.proxy_groups.clear();
    }
    if let Some(providers) = rule_providers {
        config.routing.rule_providers = providers;
    } else if was_projection {
        config.routing.rule_providers.clear();
    }
    if let Some(geoip) = geoip {
        config.routing.geoip = geoip;
    } else if was_projection {
        config.routing.geoip.clear();
    }
    if let Some(sub_rules) = sub_rules {
        config.routing.sub_rules = sub_rules;
    } else if was_projection {
        config.routing.sub_rules.clear();
    }
    if let Some(mode) = mode {
        config.routing.mode = mode;
    } else if was_projection
        && config.routing.mode == RoutingMode::Rule
        && config.routing.subscription_rules.is_empty()
        && config.routing.rules.is_empty()
    {
        config.routing.mode = RoutingMode::Global;
    }
    preserve_local_rule_dependencies(
        config,
        &prev_groups,
        &prev_providers,
        &prev_geoip,
        &endpoints,
    );
    (endpoints, skipped)
}

pub(crate) fn transport_kind(transport: &TransportConfig) -> &'static str {
    match transport {
        TransportConfig::Reality { .. } => "reality",
        TransportConfig::Ss2022 { .. } => "ss2022",
        TransportConfig::Hysteria2 { .. } => "hysteria2",
    }
}

pub(crate) fn endpoint_labels(config: &ClientConfig) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    for ep in &config.endpoints {
        let kind = transport_kind(&ep.server.transport);
        let detail = match &ep.server.dialer_proxy {
            Some(dp) => format!("{kind} via {dp}"),
            None => kind.to_owned(),
        };
        labels.insert(ep.id.clone(), format!("{} ({detail})", ep.name));
    }
    if labels.is_empty()
        && let Some(server) = &config.server
    {
        labels.insert(
            String::new(),
            format!("legacy ({})", transport_kind(&server.transport)),
        );
    }
    labels
}

pub(crate) fn routing_revision(config: &ClientConfig) -> u64 {
    let mut hasher = DefaultHasher::new();
    config.routing.hash(&mut hasher);
    config.effective_selected_id().hash(&mut hasher);
    for endpoint in &config.endpoints {
        endpoint.id.hash(&mut hasher);
        endpoint.name.hash(&mut hasher);
        endpoint.server.address.hash(&mut hasher);
        endpoint.server.dialer_proxy.hash(&mut hasher);
        transport_kind(&endpoint.server.transport).hash(&mut hasher);
    }
    hasher.finish()
}

/// Keeps the legacy selected endpoint and the built-in `GLOBAL` group in step when the
/// routing API updates either side. A GLOBAL target that is a group or a builtin leaves the
/// selected endpoint alone; a GLOBAL target that names an endpoint updates it.
pub(crate) fn sync_routing_selection(
    config: &mut ClientConfig,
    selected: Option<String>,
    global_selection: Option<String>,
) -> Result<()> {
    fn endpoint_id(config: &ClientConfig, value: &str) -> Option<String> {
        config
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == value || endpoint.name == value)
            .map(|endpoint| endpoint.id.clone())
    }
    if let (Some(selected), Some(global)) = (&selected, &global_selection)
        && let Some(global_id) = endpoint_id(config, global)
        && global_id != *selected
    {
        anyhow::bail!("selected '{selected}' and group_selections.GLOBAL '{global}' disagree");
    }
    if let Some(selected) = selected {
        config.selected = selected.clone();
        config
            .routing
            .group_selections
            .insert("GLOBAL".to_owned(), selected);
    }
    if let Some(global) = global_selection {
        if let Some(id) = endpoint_id(config, &global) {
            config.selected = id;
        }
        config
            .routing
            .group_selections
            .insert("GLOBAL".to_owned(), global);
    }
    Ok(())
}
