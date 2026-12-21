//! Configuration redaction and restart-required helpers used by the daemon API.

use crate::config::ClientConfig;
use anyhow::Result;
use serde_json::{Value, json};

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
