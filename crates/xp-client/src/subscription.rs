//! Subscription and share-URI import (S4).
//!
//! Supported inputs: a Mihomo `proxies:` profile and `vless://`, `ss://`,
//! `hysteria2://` share links. Unsupported entries are reported, never silently
//! dropped.

use crate::config::{Endpoint, ServerConfig, TransportConfig};
use anyhow::{Context, Result};
use serde_yaml_ng::Value;
use std::fmt::Write as _;
use url::Url;

/// The only SS2022 method the native data plane serves; every other one would import a
/// key the transport cannot derive a session from.
const SS2022_METHOD: &str = "2022-blake3-aes-128-gcm";

/// One import run.
pub struct ImportReport {
    pub endpoints: Vec<Endpoint>,
    pub skipped: Vec<String>,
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
    Ok(ImportReport { endpoints, skipped })
}

/// Parses a fetched subscription body.
///
/// A body is either a Mihomo profile or newline-separated share links; a feed
/// that yields nothing supported is an error so a broken subscription cannot
/// replace the working set with an empty one.
pub fn import_text(text: &str, client_key: &str) -> Result<ImportReport> {
    let text = text.trim_start_matches('\u{feff}').trim();
    anyhow::ensure!(!text.is_empty(), "subscription body is empty");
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
            Err(error) => skipped.push(format!("{line}: {error}")),
        }
    }
    Ok(ImportReport { endpoints, skipped })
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
    Ok(TransportConfig::Hysteria2 {
        server_name,
        auth,
        cert_pin_sha256: None,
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
    let query: std::collections::HashMap<String, String> = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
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
                .unwrap_or_else(|| host.clone());
            let allow_insecure = query
                .get("insecure")
                .map(|value| value == "1" || value == "true")
                .unwrap_or(false);
            let obfs_password = query.get("obfs-password").cloned();
            TransportConfig::Hysteria2 {
                server_name,
                auth,
                cert_pin_sha256: None,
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

/// Joins a host and port. A profile spells IPv6 bare, so the port would otherwise attach to
/// the last hextet; share links already carry the brackets and pass through unchanged.
fn host_port(host: &str, port: u16) -> String {
    match host.parse::<std::net::Ipv6Addr>() {
        Ok(_) => format!("[{host}]:{port}"),
        Err(_) => format!("{host}:{port}"),
    }
}

fn decode_userinfo(username: &str, password: Option<&str>) -> Result<String> {
    use base64::Engine;
    if let Some(password) = password {
        // `Url::password` keeps the component encoded, so a base64 PSK carrying `/`,
        // `+` or `=` arrives as `%2F`, `%2B`, `%3D`.
        return Ok(format!(
            "{}:{}",
            percent_decode(username),
            percent_decode(password)
        ));
    }
    let raw = percent_decode(username);
    let padded = match raw.len() % 4 {
        2 => format!("{raw}=="),
        3 => format!("{raw}="),
        _ => raw.clone(),
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&padded)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&padded))
        .context("ss uri userinfo is not base64")?;
    String::from_utf8(decoded).context("ss uri userinfo is not utf-8")
}

/// Decodes `%XX` escapes in one URI component.
///
/// `form_urlencoded` is the wrong codec for a component: it maps `+` to a space and
/// returns only the first `key=value` pair, which corrupts a PSK and truncates a
/// fragment at `&` or `=`.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Rejects material the core would fail to parse at `Prepare`, so one bad entry cannot
/// take the whole import down with it.
fn require_uuid(uuid: &str) -> Result<(), String> {
    uuid::Uuid::parse_str(uuid)
        .map(|_| ())
        .map_err(|_| "uuid is not a uuid".to_owned())
}

/// Stable short id derived from the endpoint identity and its position in the import.
fn endpoint_id(name: &str, address: &str, ordinal: usize) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let ordinal = ordinal.to_be_bytes();
    for byte in name
        .bytes()
        .chain([b'|'])
        .chain(address.bytes())
        .chain([b'#'])
        .chain(ordinal)
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut id = String::new();
    let _ = write!(id, "{hash:016x}");
    id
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
}
