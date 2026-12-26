//! Configuration redaction and restart-required helpers used by the daemon API.

use crate::config::{ClientConfig, Endpoint, TransportConfig, validate_server};
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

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
    let mut old_by_name: BTreeMap<String, (String, String)> = BTreeMap::new();
    for endpoint in old_endpoints {
        let key = (endpoint.name.clone(), endpoint.server.address.clone());
        old_by_name.entry(endpoint.name.clone()).or_insert(key);
    }
    let mut new_by_key = BTreeMap::new();
    let mut new_by_name = BTreeMap::new();
    let mut new_ids = BTreeSet::new();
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
            if old_by_name.get(&key.0) == Some(key)
                && let Some(id) = new_by_name.get(&key.0)
            {
                return Some(id.clone());
            }
            return None;
        }
        if let Some(old) = old_by_name.get(value) {
            return new_by_key
                .get(old)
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
    for group in &mut config.routing.proxy_groups {
        group.proxies = std::mem::take(&mut group.proxies)
            .into_iter()
            .filter_map(|member| map(&member))
            .collect();
        group.default_selected = group.default_selected.take().and_then(|value| map(&value));
    }
    config.routing.rules = remap_local_rule_targets(
        std::mem::take(&mut config.routing.rules),
        &old_by_id,
        &old_by_name,
        &new_ids,
        &map,
    );
}

fn remap_local_rule_targets(
    rules: Vec<String>,
    old_by_id: &BTreeMap<String, (String, String)>,
    old_by_name: &BTreeMap<String, (String, String)>,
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
        if empty.is_empty() {
            break;
        }
        config
            .routing
            .proxy_groups
            .retain(|group| !empty.contains(&group.name));
        config
            .routing
            .group_selections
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
    config: &ClientConfig,
    endpoints: Vec<Endpoint>,
) -> (Vec<Endpoint>, Vec<String>) {
    // The QUIC client has no interface binding, so a feed that mixes hysteria2 with the
    // other transports stays importable: the entries it cannot honour are reported.
    let bound = config.wan_iface.is_some();
    let mut kept = Vec::with_capacity(endpoints.len());
    let mut skipped = Vec::new();
    for endpoint in endpoints {
        if bound && matches!(endpoint.server.transport, TransportConfig::Hysteria2 { .. }) {
            skipped.push(format!(
                "{}: hysteria2 needs wan_iface cleared",
                endpoint.name
            ));
        } else if let Err(error) = validate_server(&endpoint.name, &endpoint.server, bound) {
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

pub(crate) fn transport_kind(transport: &TransportConfig) -> &'static str {
    match transport {
        TransportConfig::Reality { .. } => "reality",
        TransportConfig::Ss2022 { .. } => "ss2022",
        TransportConfig::Hysteria2 { .. } => "hysteria2",
    }
}

pub(crate) fn routing_revision(config: &ClientConfig) -> u64 {
    let mut hasher = DefaultHasher::new();
    config.routing.hash(&mut hasher);
    config.effective_selected_id().hash(&mut hasher);
    for endpoint in &config.endpoints {
        endpoint.id.hash(&mut hasher);
        endpoint.name.hash(&mut hasher);
        endpoint.server.address.hash(&mut hasher);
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
