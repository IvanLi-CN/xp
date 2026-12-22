//! Configuration redaction and restart-required helpers used by the daemon API.

use crate::config::{ClientConfig, Endpoint, TransportConfig, validate_server};
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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
    let old: BTreeMap<&str, (&str, &str)> = old_endpoints
        .iter()
        .map(|endpoint| {
            (
                endpoint.id.as_str(),
                (endpoint.name.as_str(), endpoint.server.address.as_str()),
            )
        })
        .collect();
    let new: BTreeMap<(&str, &str), String> = config
        .endpoints
        .iter()
        .map(|endpoint| {
            (
                (endpoint.name.as_str(), endpoint.server.address.as_str()),
                endpoint.id.clone(),
            )
        })
        .collect();
    let new_ids: BTreeSet<&str> = config
        .endpoints
        .iter()
        .map(|endpoint| endpoint.id.as_str())
        .collect();
    let map = |value: &str| -> Option<String> {
        if new_ids.contains(value) {
            return Some(value.to_owned());
        }
        if let Some(key) = old.get(value) {
            return new.get(key).cloned();
        }
        // Not an endpoint id in either document: a group name, DIRECT, REJECT, etc.
        Some(value.to_owned())
    };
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
