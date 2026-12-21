//! Subscription and share-URI import (S4).
//!
//! Supported inputs: a Mihomo `proxies:` profile and `vless://`, `ss://`,
//! `hysteria2://` share links. Unsupported entries are reported, never silently
//! dropped.

use crate::config::{Endpoint, ServerConfig, TransportConfig};
use crate::policy_groups::ProxyGroup;
use crate::subscription_util::{
    decode_userinfo, endpoint_id, host_port, percent_decode, require_uuid,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_yaml_ng::Value;
use std::collections::BTreeMap;
use url::Url;

/// The only SS2022 method the native data plane serves; every other one would import a
/// key the transport cannot derive a session from.
const SS2022_METHOD: &str = "2022-blake3-aes-128-gcm";

/// One import run.
#[derive(Debug)]
pub struct ImportReport {
    pub endpoints: Vec<Endpoint>,
    pub skipped: Vec<String>,
    /// Present only when the body was a cluster projection.
    pub policy: Option<ProjectionPolicy>,
    /// Present when the body was a Mihomo profile: its ordered `rules:` lines, kept as
    /// subscription rules. Share links and projections carry no rules.
    pub rules: Option<Vec<String>>,
    /// Present when the body was a Mihomo profile with a `proxy-groups:` block.
    pub groups: Option<Vec<ProxyGroup>>,
}

/// Parses a Mihomo profile. `client_key` fills the REALITY client private key.
pub fn import_mihomo(text: &str, client_key: &str) -> Result<ImportReport> {
    let document: Value = serde_yaml_ng::from_str(text).context("parse mihomo profile")?;
    let proxies = document
        .get("proxies")
        .and_then(Value::as_sequence)
        .context("profile has no proxies list")?;
    let mut endpoints = Vec::new();
    let mut skipped = Vec::new();
    for (index, proxy) in proxies.iter().enumerate() {
        match proxy_to_endpoint(proxy, client_key, index) {
            Ok(endpoint) => endpoints.push(endpoint),
            Err(reason) => {
                let name = proxy
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>");
                skipped.push(format!("{name}: {reason}"));
            }
        }
    }
    let rules = profile_rules(&document, &mut skipped);
    let groups = profile_groups(&document, &mut skipped);
    Ok(ImportReport {
        endpoints,
        skipped,
        policy: None,
        rules: Some(rules),
        groups,
    })
}

fn profile_groups(document: &Value, skipped: &mut Vec<String>) -> Option<Vec<ProxyGroup>> {
    let value = document.get("proxy-groups")?;
    let Some(sequence) = value.as_sequence() else {
        skipped.push("proxy-groups: not a list".into());
        return Some(Vec::new());
    };
    let mut groups = Vec::new();
    for (index, item) in sequence.iter().enumerate() {
        match serde_yaml_ng::from_value::<ProxyGroup>(item.clone()) {
            Ok(group) => groups.push(group),
            Err(error) => skipped.push(format!("proxy-groups[{}]: {error}", index + 1)),
        }
    }
    Some(groups)
}

fn profile_rules(document: &Value, skipped: &mut Vec<String>) -> Vec<String> {
    let Some(sequence) = document.get("rules").and_then(Value::as_sequence) else {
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
    if let Ok(document) = serde_yaml_ng::from_str::<Value>(text)
        && document.get("proxies").is_some()
    {
        return import_mihomo(text, client_key);
    }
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
        policy: None,
        rules: None,
        groups: None,
    })
}

/// The policy block of a cluster projection (managed-client SPEC).
#[derive(Debug, Clone, Default)]
pub struct ProjectionPolicy {
    pub generation: String,
    pub interval_secs: Option<u64>,
    pub preferred_selected: String,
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
    let policy = ProjectionPolicy {
        generation: document.generation,
        interval_secs: document
            .policy
            .as_ref()
            .and_then(|policy| policy.interval_secs),
        preferred_selected: document
            .policy
            .as_ref()
            .and_then(|policy| policy.preferred_selected.clone())
            .unwrap_or_default(),
    };
    Ok(ImportReport {
        endpoints,
        skipped,
        policy: Some(policy),
        rules: None,
        groups: None,
    })
}

impl ProjectionEndpoint {
    fn into_endpoint(self, name: String, client_key: &str) -> Result<Endpoint, String> {
        if self.id.is_empty() {
            return Err(format!(
                "{name}: the cluster sent an endpoint without an id"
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
            server: ServerConfig {
                address: self.address,
                transport,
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
        "hysteria2" | "hy2" => hysteria2_transport(proxy, host)?,
        other => return Err(format!("unsupported type {other}")),
    };
    let id = endpoint_id(&name, &address, ordinal);
    Ok(Endpoint {
        id,
        name,
        server: ServerConfig { address, transport },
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
        server: ServerConfig { address, transport },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = r#"
proxies:
  - name: reality-a
    type: vless
    server: edge.example.com
    port: 443
    uuid: 11111111-2222-3333-4444-555555555555
    tls: true
    servername: example.com
    network: xhttp
    xhttp-opts:
      path: /xp-xhttp
    reality-opts:
      public-key: pubkeyA
      short-id: "0123456789abcdef"
  - name: ss-a
    type: ss
    server: 203.0.113.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "serverpsk:userpsk"
  - name: hy-a
    type: hysteria2
    server: hy.example.com
    port: 8443
    password: secret
    sni: hy.example.com
    skip-cert-verify: true
    obfs-password: obfs
  - name: vmess-a
    type: vmess
    server: v.example.com
    port: 443
"#;

    #[test]
    fn imports_supported_proxies_and_reports_skips() {
        let report = import_mihomo(PROFILE, "clientkey").expect("import");
        assert_eq!(report.endpoints.len(), 3);
        assert_eq!(report.skipped.len(), 1);
        assert!(report.skipped[0].starts_with("vmess-a"));

        let reality = &report.endpoints[0];
        assert_eq!(reality.name, "reality-a");
        assert_eq!(reality.server.address, "edge.example.com:443");
        match &reality.server.transport {
            TransportConfig::Reality {
                server_name,
                server_public_key,
                short_id,
                path,
                private_key,
                ..
            } => {
                assert_eq!(server_name, "example.com");
                assert_eq!(server_public_key, "pubkeyA");
                assert_eq!(short_id, "0123456789abcdef");
                assert_eq!(path, "/xp-xhttp");
                assert_eq!(private_key, "clientkey");
            }
            other => panic!("unexpected transport {other:?}"),
        }
        match &report.endpoints[1].server.transport {
            TransportConfig::Ss2022 {
                server_psk,
                user_psk,
            } => {
                assert_eq!(server_psk, "serverpsk");
                assert_eq!(user_psk, "userpsk");
            }
            other => panic!("unexpected transport {other:?}"),
        }
        match &report.endpoints[2].server.transport {
            TransportConfig::Hysteria2 {
                allow_insecure,
                obfs_password,
                ..
            } => {
                assert!(allow_insecure);
                assert_eq!(obfs_password.as_deref(), Some("obfs"));
            }
            other => panic!("unexpected transport {other:?}"),
        }
    }

    #[test]
    fn ids_are_stable() {
        let first = import_mihomo(PROFILE, "k").expect("import");
        let second = import_mihomo(PROFILE, "k").expect("import");
        let ids: Vec<_> = first.endpoints.iter().map(|e| e.id.clone()).collect();
        let again: Vec<_> = second.endpoints.iter().map(|e| e.id.clone()).collect();
        assert_eq!(ids, again);
    }

    #[test]
    fn imports_vless_uri() {
        let uri = "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443\
?sni=example.com&pbk=pubkeyA&sid=abcd&type=xhttp&path=%2Fxp-xhttp#reality-uri";
        let endpoint = import_uri(uri, "clientkey").expect("uri");
        assert_eq!(endpoint.name, "reality-uri");
        assert_eq!(endpoint.server.address, "edge.example.com:443");
        match endpoint.server.transport {
            TransportConfig::Reality {
                server_name, path, ..
            } => {
                assert_eq!(server_name, "example.com");
                assert_eq!(path, "/xp-xhttp");
            }
            other => panic!("unexpected transport {other:?}"),
        }
    }

    #[test]
    fn rejects_a_vless_share_uri_with_flow() {
        let uri = "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443\
?sni=example.com&pbk=pubkeyA&sid=abcd&type=xhttp&flow=xtls-rprx-vision#flow";
        let error = import_uri(uri, "clientkey").expect_err("flow must be rejected");
        assert!(format!("{error}").contains("flow"), "{error}");
    }

    #[test]
    fn imports_hysteria2_uri() {
        let endpoint = import_uri(
            "hysteria2://secret@hy.example.com:8443?sni=hy.example.com#hy",
            "k",
        )
        .expect("uri");
        assert_eq!(endpoint.server.address, "hy.example.com:8443");
        assert!(matches!(
            endpoint.server.transport,
            TransportConfig::Hysteria2 { .. }
        ));
    }

    #[test]
    fn hysteria2_auth_is_the_user_password_pair() {
        // The server authorizes a `userpass` credential, so the imported auth has to carry
        // both halves; a bare password was accepted into the document and then rejected by
        // the listener at dial time.
        for uri in [
            "hysteria2://u1%3As3cret@hy.example.com:8443?sni=hy.example.com#hy",
            "hysteria2://u1:s3cret@hy.example.com:8443?sni=hy.example.com#hy",
        ] {
            let endpoint = import_uri(uri, "k").expect("uri");
            match endpoint.server.transport {
                TransportConfig::Hysteria2 { auth, .. } => assert_eq!(auth, "u1:s3cret", "{uri}"),
                other => panic!("unexpected transport {other:?}"),
            }
        }
    }

    #[test]
    fn imports_a_profile_body() {
        let body = concat!(
            "proxies:\n",
            "  - name: box\n",
            "    type: vless\n",
            "    server: edge.example.com\n",
            "    port: 443\n",
            "    uuid: 11111111-2222-3333-4444-555555555555\n",
            "    tls: true\n",
            "    network: xhttp\n",
            "    servername: example.com\n",
            "    reality-opts:\n",
            "      public-key: pubkeyA\n",
            "      short-id: abcd\n",
            "    xhttp-opts:\n",
            "      path: /xp-xhttp\n",
        );
        let report = import_text(body, "k").expect("profile");
        assert_eq!(report.endpoints.len(), 1);
        assert!(report.skipped.is_empty());
    }

    #[test]
    fn imports_profile_rules_as_subscription_rules() {
        let body = format!(
            "{PROFILE}\nrules:\n  - DOMAIN-SUFFIX,example.com,PROXY\n  - GEOIP,CN,DIRECT\n"
        );
        let report = import_text(&body, "k").expect("profile");
        assert_eq!(
            report.rules,
            Some(vec![
                "DOMAIN-SUFFIX,example.com,PROXY".to_string(),
                "GEOIP,CN,DIRECT".to_string(),
            ])
        );
        let uri = import_text("ss://YWVzLTI1Ni1nY206cGFzcw@example.com:8388#x", "k");
        assert!(uri.is_err() || uri.expect("uri").rules.is_none());
    }

    #[test]
    fn imports_a_share_link_list() {
        let body = concat!(
            "# feed\n",
            "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443",
            "?sni=example.com&pbk=pubkeyA&sid=abcd&type=xhttp&path=%2Fxp-xhttp#one\n\n",
            "hysteria2://secret@hy.example.com:8443?sni=hy.example.com#two\n",
        );
        let report = import_text(body, "k").expect("list");
        assert_eq!(report.endpoints.len(), 2);
    }

    #[test]
    fn a_body_without_supported_entries_yields_nothing() {
        let report = import_text("not a subscription\n", "k").expect("parse");
        assert!(report.endpoints.is_empty());
        assert_eq!(report.skipped.len(), 1);
    }

    #[test]
    fn percent_escapes_decode_without_touching_a_plus() {
        assert_eq!(percent_decode("a+b%2Fc%3D"), "a+b/c=");
        assert_eq!(percent_decode("node=backup&x"), "node=backup&x");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
    }

    #[test]
    fn an_ss_password_arrives_decoded() {
        let endpoint = import_uri(
            "ss://2022-blake3-aes-128-gcm:a%2Bb%2Fc%3D:d%3D@host.example.com:8388#tokyo+1",
            "k",
        )
        .expect("uri");
        match endpoint.server.transport {
            TransportConfig::Ss2022 {
                server_psk,
                user_psk,
            } => {
                assert_eq!(server_psk, "a+b/c=");
                assert_eq!(user_psk, "d=");
            }
            other => panic!("unexpected transport {other:?}"),
        }
        assert_eq!(endpoint.name, "tokyo+1");
    }

    #[test]
    fn same_name_and_address_keep_distinct_ids() {
        let body = concat!(
            "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443",
            "?sni=a&pbk=k&type=xhttp#same\n",
            "vless://11111111-2222-3333-4444-666666666666@edge.example.com:443",
            "?sni=a&pbk=k&type=xhttp#same\n",
        );
        let report = import_text(body, "k").expect("import");
        assert_eq!(report.endpoints.len(), 2);
        assert_ne!(report.endpoints[0].id, report.endpoints[1].id);
    }

    #[test]
    fn rejects_a_uuid_the_core_cannot_parse() {
        let error = import_uri(
            "vless://not-a-uuid@edge.example.com:443?sni=a&pbk=k&type=xhttp#x",
            "k",
        )
        .expect_err("must reject");
        assert!(format!("{error}").contains("uuid"), "{error}");
    }

    const PROJECTION: &str = r#"{
      "schema_version": 1,
      "generation": "abc",
      "endpoints": [
        {"id": "e1", "name": "alice-n1-a", "address": "a.example.com:443",
         "transport": {"kind": "ss2022", "server_psk": "c2VydmVy", "user_psk": "dXNlcg=="}},
        {"id": "e2", "name": "alice-n1-b", "address": "b.example.com:8443",
         "transport": {"kind": "unsupported",
                       "reason": "reality vision_tcp is not served by xp-client"}},
        {"id": "e3", "name": "alice-n1-c", "address": "c.example.com:443",
         "transport": {"kind": "reality", "server_name": "sni.example.com",
                       "server_public_key": "pbk", "short_id": "ab",
                       "path": "/xp-xhttp",
                       "uuid": "11111111-2222-3333-4444-555555555555"}}
      ],
      "policy": {"interval_secs": 1800, "preferred_selected": "e3",
                 "names": {"e1": "renamed"}},
      "quota": {"read_only": true, "usage_included": false, "limits": []}
    }"#;

    #[test]
    fn a_projection_replaces_the_set_and_names_what_it_cannot_dial() {
        let report = import_text(PROJECTION, "client-key").expect("import");
        assert_eq!(report.endpoints.len(), 2);
        assert_eq!(report.endpoints[0].id, "e1");
        // A cluster display name wins over the rendered default.
        assert_eq!(report.endpoints[0].name, "renamed");
        assert_eq!(report.endpoints[1].id, "e3");
        // The client's own REALITY key fills the field the cluster never sends.
        match &report.endpoints[1].server.transport {
            TransportConfig::Reality { private_key, .. } => {
                assert_eq!(private_key, "client-key");
            }
            other => panic!("unexpected transport {other:?}"),
        }
        assert_eq!(report.skipped.len(), 1);
        assert!(
            report.skipped[0].contains("vision_tcp"),
            "{:?}",
            report.skipped
        );
        let policy = report.policy.expect("policy");
        assert_eq!(policy.generation, "abc");
        assert_eq!(policy.interval_secs, Some(1800));
        assert_eq!(policy.preferred_selected, "e3");
    }

    #[test]
    fn an_empty_projection_is_an_answer_not_a_broken_body() {
        let body = r#"{"schema_version":1,"generation":"g","endpoints":[]}"#;
        let report = import_text(body, "k").expect("import");
        assert!(report.endpoints.is_empty());
        assert!(report.skipped.is_empty());
        assert!(report.policy.is_some());
    }

    #[test]
    fn a_projection_from_a_newer_schema_is_rejected() {
        let error =
            import_text(r#"{"schema_version":2,"endpoints":[]}"#, "k").expect_err("must reject");
        assert!(format!("{error}").contains("schema_version"), "{error}");
    }

    const SHARED_PROJECTION: &str =
        include_str!("../../../docs/specs/managed-client/fixtures/projection-v1.json");

    #[test]
    fn the_shared_fixture_parses_into_endpoints_and_policy() {
        let report = import_text(SHARED_PROJECTION, "client-key").expect("import");
        assert_eq!(report.endpoints.len(), 3);
        assert_eq!(report.endpoints.len() + report.skipped.len(), 4);
        let ids: Vec<&str> = report
            .endpoints
            .iter()
            .map(|endpoint| endpoint.id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["endpoint-reality", "endpoint-ss2022", "endpoint-hysteria2"]
        );
        let policy = report.policy.expect("policy");
        assert_eq!(policy.generation.len(), 64);
        assert_eq!(policy.interval_secs, Some(86_400));
        assert_eq!(policy.preferred_selected, "endpoint-ss2022");
    }
    #[test]
    fn imports_proxy_groups_from_a_mihomo_profile() {
        let body = concat!(
            "proxies:\n",
            "  - name: box\n",
            "    type: vless\n",
            "    server: edge.example.com\n",
            "    port: 443\n",
            "    uuid: 11111111-2222-3333-4444-555555555555\n",
            "    tls: true\n",
            "    network: xhttp\n",
            "    servername: example.com\n",
            "    reality-opts:\n",
            "      public-key: pubkeyA\n",
            "      short-id: abcd\n",
            "    xhttp-opts:\n",
            "      path: /xp-xhttp\n",
            "proxy-groups:\n",
            "  - name: Proxy\n",
            "    type: select\n",
            "    proxies: [box, DIRECT]\n",
            "    default-selected: box\n",
            "  - name: Auto\n",
            "    type: url-test\n",
            "    proxies: [Proxy]\n",
            "    url: https://www.gstatic.com/generate_204\n",
            "rules:\n",
            "  - DOMAIN-SUFFIX,example.com,Proxy\n",
        );
        let report = import_text(body, "k").expect("profile");
        let groups = report.groups.expect("groups");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "Proxy");
        assert_eq!(groups[0].kind, crate::policy_groups::GroupType::Select);
        assert_eq!(groups[0].default_selected.as_deref(), Some("box"));
        assert_eq!(groups[1].kind, crate::policy_groups::GroupType::UrlTest);
        assert_eq!(report.rules.expect("rules").len(), 1);
    }
}
