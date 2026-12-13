use base64::Engine as _;
use rand::{CryptoRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::net::SocketAddr;

pub const SS2022_METHOD_2022_BLAKE3_AES_128_GCM: &str = "2022-blake3-aes-128-gcm";
pub const SS2022_PSK_LEN_BYTES_AES_128: usize = 16;

// Xray-core's `xray x25519` uses base64.RawURLEncoding (no padding) for the private key input.
// Ref: XTLS/Xray-core `main/commands/all/x25519.go`.
pub const REALITY_X25519_PRIVATE_KEY_LEN_BYTES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RealityConfig {
    pub dest: String,
    pub server_names: Vec<String>,
    #[serde(default)]
    pub server_names_source: RealityServerNamesSource,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CanaryUpstreamMode {
    #[default]
    Auto,
    Http1,
    H2c,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanaryUpstreamConfig {
    pub url: String,
    #[serde(default)]
    pub mode: CanaryUpstreamMode,
}

pub const MIHOMO_SMUX_DEFAULT_MAX_CONNECTIONS: u16 = 4;
pub const MIHOMO_SMUX_DEFAULT_MIN_STREAMS: u16 = 4;
pub const MIHOMO_SMUX_MAX_CONNECTIONS_MAX: u16 = 16;
pub const MIHOMO_SMUX_MIN_STREAMS_MAX: u16 = 64;
pub const VLESS_XHTTP_PATH: &str = "/xp-xhttp";

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VlessRealityTransport {
    #[default]
    VisionTcp,
    Xhttp,
}

impl VlessRealityTransport {
    pub(crate) fn is_vision_tcp(&self) -> bool {
        matches!(self, Self::VisionTcp)
    }

    pub(crate) fn mesh_label(&self) -> &'static str {
        if self.is_vision_tcp() {
            "vision_tcp"
        } else {
            "xhttp_reality_fallback"
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MihomoSmuxConfig {
    pub enabled: bool,
    pub max_connections: u16,
    pub min_streams: u16,
    pub only_tcp: bool,
}

impl Default for MihomoSmuxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_connections: MIHOMO_SMUX_DEFAULT_MAX_CONNECTIONS,
            min_streams: MIHOMO_SMUX_DEFAULT_MIN_STREAMS,
            only_tcp: true,
        }
    }
}

impl MihomoSmuxConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_connections == 0 || self.max_connections > MIHOMO_SMUX_MAX_CONNECTIONS_MAX {
            return Err("max_connections must be between 1 and 16");
        }
        if self.min_streams == 0 || self.min_streams > MIHOMO_SMUX_MIN_STREAMS_MAX {
            return Err("min_streams must be between 1 and 64");
        }
        Ok(())
    }
}

/// Client-side XHTTP connection reuse policy. Range values use Mihomo's
/// inclusive `min-max` syntax; `0` disables the corresponding limit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MihomoXmuxConfig {
    pub max_connections: String,
    pub max_concurrency: String,
    pub c_max_reuse_times: String,
    pub h_max_reusable_secs: String,
    pub h_keep_alive_period: i32,
}

impl Default for MihomoXmuxConfig {
    fn default() -> Self {
        Self {
            max_connections: "1".into(),
            max_concurrency: "0".into(),
            c_max_reuse_times: "0".into(),
            h_max_reusable_secs: "0".into(),
            h_keep_alive_period: -1,
        }
    }
}

impl MihomoXmuxConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        fn range(value: &str) -> Option<(u32, u32)> {
            let mut parts = value.split('-');
            let parse = |part: &str| {
                (!part.is_empty()
                    && (part == "0" || !part.starts_with('0'))
                    && part.bytes().all(|c| c.is_ascii_digit()))
                .then(|| part.parse::<i32>().ok())
                .flatten()
                .map(|n| n as u32)
            };
            let first = parse(parts.next()?)?;
            let last = match parts.next() {
                Some(last) => parse(last)?,
                None => first,
            };
            (parts.next().is_none() && first <= last).then_some((first, last))
        }

        let connections = range(&self.max_connections).ok_or("invalid max_connections")?;
        let concurrency = range(&self.max_concurrency).ok_or("invalid max_concurrency")?;
        if (connections.0 > 0) == (concurrency.0 > 0)
            || (connections.0 == 0 && self.max_connections != "0")
            || (concurrency.0 == 0 && self.max_concurrency != "0")
        {
            return Err("exactly one XMUX connection strategy must be enabled");
        }
        range(&self.c_max_reuse_times).ok_or("invalid c_max_reuse_times")?;
        range(&self.h_max_reusable_secs).ok_or("invalid h_max_reusable_secs")?;
        if self.h_keep_alive_period < -1 {
            return Err("h_keep_alive_period must be -1 or greater");
        }
        Ok(())
    }
}

#[cfg(test)]
mod xmux_tests {
    use super::MihomoXmuxConfig;

    #[test]
    fn validates_mutually_exclusive_strategies_and_ranges() {
        let mut config = MihomoXmuxConfig::default();
        assert!(config.validate().is_ok());
        config.max_connections = "0".into();
        config.max_concurrency = "16-32".into();
        config.c_max_reuse_times = "20-40".into();
        config.h_max_reusable_secs = "120-240".into();
        assert!(config.validate().is_ok());
        config.c_max_reuse_times = "0-2".into();
        config.h_max_reusable_secs = "0-60".into();
        assert!(config.validate().is_ok());
        for invalid in ["", "-1", "32-16", "0-2", "1-2-3", "2147483648"] {
            config.max_concurrency = invalid.into();
            assert!(config.validate().is_err(), "accepted {invalid}");
        }
        config.max_concurrency = "1".into();
        config.max_connections = "1".into();
        assert!(config.validate().is_err());
        config.max_connections = "0".into();
        config.h_keep_alive_period = -2;
        assert!(config.validate().is_err());
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RealityServerNamesSource {
    #[default]
    Manual,
    Global,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RealityKeys {
    pub private_key: String,
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VlessRealityVisionTcpEndpointMeta {
    pub reality: RealityConfig,
    pub reality_keys: RealityKeys,
    pub short_ids: Vec<String>,
    pub active_short_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canary_upstream: Option<CanaryUpstreamConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_authorities: Vec<String>,
    #[serde(default)]
    pub mihomo_smux: MihomoSmuxConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mihomo_xmux: Option<MihomoXmuxConfig>,
    #[serde(default, skip_serializing_if = "VlessRealityTransport::is_vision_tcp")]
    pub transport: VlessRealityTransport,
    #[serde(default)]
    pub managed_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VlessIngressOwner {
    Xray,
    Native,
}

/// Missing owner metadata is deliberately treated as Xray for backwards compatibility.
pub fn vless_ingress_owner(meta: &serde_json::Value) -> VlessIngressOwner {
    match meta
        .get("ingress_owner")
        .and_then(serde_json::Value::as_str)
    {
        Some("native") => VlessIngressOwner::Native,
        _ => VlessIngressOwner::Xray,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ss2022EndpointMeta {
    pub method: String,
    pub server_psk_b64: String,
    #[serde(default)]
    pub mihomo_smux: MihomoSmuxConfig,
    #[serde(default)]
    pub managed_default: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Hysteria2TlsMode {
    #[default]
    Managed,
    SelfSigned,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hysteria2BandwidthConfig {
    pub up_mbps: u32,
    pub down_mbps: u32,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Hysteria2MasqueradeMode {
    Proxy,
    File,
    #[default]
    String,
    NotFound,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hysteria2MasqueradeConfig {
    #[serde(default)]
    pub mode: Hysteria2MasqueradeMode,
    #[serde(default)]
    pub target: String,
    #[serde(default = "default_masquerade_status")]
    pub status: u16,
}

impl Default for Hysteria2MasqueradeConfig {
    fn default() -> Self {
        Self {
            mode: Hysteria2MasqueradeMode::Proxy,
            target: String::new(),
            status: default_masquerade_status(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hysteria2PortRange {
    pub start: u16,
    pub end: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hysteria2EndpointMeta {
    #[serde(default)]
    pub tls_mode: Hysteria2TlsMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_pin_sha256: Option<String>,
    /// PEM certificate for `self_signed` mode. Absent for managed endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_pem: Option<String>,
    /// Address clients dial instead of the node access host. SNI and the certificate stay on
    /// the node access host, so a node reachable only over IPv6 can advertise its literal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obfs_password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<Hysteria2BandwidthConfig>,
    #[serde(default)]
    pub masquerade: Hysteria2MasqueradeConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Hysteria2PortRange>,
    #[serde(default = "default_hysteria2_hop_interval")]
    pub hop_interval_secs: u16,
}

fn default_masquerade_status() -> u16 {
    404
}

/// Normalize an optional Hysteria2 advertise host. Brackets around an IPv6 literal are
/// stripped for storage; the subscription re-adds them where a URI authority needs them.
pub fn normalize_hysteria2_advertise_host(value: &str) -> Result<Option<String>, &'static str> {
    let host = value.trim().trim_matches(['[', ']']).trim();
    if host.is_empty() {
        return Ok(None);
    }
    if host.len() > 255
        || host.contains(char::is_whitespace)
        || host.contains('/')
        || host.contains('@')
    {
        return Err("advertise host is invalid");
    }
    Ok(Some(host.to_string()))
}

/// Generated self-signed material for one Hysteria2 endpoint.
pub struct Hysteria2SelfSigned {
    pub cert_pem: String,
    pub key_pem: String,
    pub pin_sha256: String,
}

#[derive(Clone)]
pub struct Hysteria2LocalKey {
    key_pem: String,
    key_path: std::path::PathBuf,
}

impl Hysteria2LocalKey {
    pub fn key_path(&self) -> &std::path::Path {
        &self.key_path
    }

    pub fn load_or_create(data_dir: &std::path::Path) -> anyhow::Result<Self> {
        let path = data_dir.join("hysteria2-self-signed-key.pem");
        if let Ok(key_pem) = std::fs::read_to_string(&path) {
            return Ok(Self {
                key_pem,
                key_path: path,
            });
        }
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let key_pem = key.serialize_pem();
        std::fs::create_dir_all(data_dir)?;
        let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        crate::cluster_metadata::write_atomic_private_strict(&temporary, key_pem.as_bytes())?;
        match std::fs::hard_link(&temporary, &path) {
            Ok(()) => std::fs::remove_file(&temporary)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&temporary)?;
                return Self::load_or_create(data_dir);
            }
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error.into());
            }
        }
        Ok(Self {
            key_pem,
            key_path: path,
        })
    }

    /// Loads the node-local key only when it already exists.
    ///
    /// A missing key must never be replaced silently: the endpoint metadata already carries a
    /// certificate signed by the original key, and a fresh key would not match it.
    pub fn load_existing(data_dir: &std::path::Path) -> Option<Self> {
        let path = data_dir.join("hysteria2-self-signed-key.pem");
        std::fs::read_to_string(&path).ok().map(|key_pem| Self {
            key_pem,
            key_path: path,
        })
    }
}

pub fn generate_hysteria2_self_signed(
    host: &str,
    data_dir: &std::path::Path,
) -> anyhow::Result<Hysteria2SelfSigned> {
    let key = Hysteria2LocalKey::load_or_create(data_dir)?;
    let keypair = rcgen::KeyPair::from_pem(&key.key_pem)?;
    let mut params = rcgen::CertificateParams::new(vec![host.to_string()])?;
    let issued = time::OffsetDateTime::now_utc();
    params.not_before = issued - time::Duration::minutes(5);
    params.not_after = issued + time::Duration::days(3652);
    let cert = params.self_signed(&keypair)?;
    let pin_sha256 = hex::encode(sha2::Sha256::digest(cert.der()));
    Ok(Hysteria2SelfSigned {
        cert_pem: cert.pem(),
        key_pem: key.key_pem,
        pin_sha256,
    })
}

/// Generates a fresh Salamander password for a Hysteria2 endpoint.
pub fn generate_hysteria2_obfs_password() -> String {
    let bytes: [u8; 32] = rand::random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn default_hysteria2_hop_interval() -> u16 {
    30
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateShortIdResult {
    pub active_short_id: String,
    pub short_ids: Vec<String>,
}

pub fn validate_reality_server_name(host: &str) -> Result<(), &'static str> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("server_name is required");
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        return Err("server_name must not contain spaces");
    }

    // Common copy/paste mistakes: URL / path / host:port / wildcard.
    if trimmed.contains("://") {
        return Err("server_name must not include scheme (://)");
    }
    if trimmed.contains('/') {
        return Err("server_name must not include path (/)");
    }
    if trimmed.contains(':') {
        return Err("server_name must not include port (:)");
    }
    if trimmed.contains('*') {
        return Err("server_name must not include wildcard (*)");
    }

    // RFC 1035/1123-ish hostname rules (ASCII only).
    if trimmed.len() > 253 {
        return Err("server_name is too long (max 253)");
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') {
        return Err("server_name must not start or end with a dot (.)");
    }
    if trimmed.contains("..") {
        return Err("server_name must not contain consecutive dots (..)");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err("server_name must be a valid hostname (letters/digits/dots/hyphens)");
    }

    let labels: Vec<&str> = trimmed.split('.').collect();
    if labels.len() < 2 {
        return Err("server_name must contain at least one dot (example.com)");
    }

    // Heuristic: public TLDs are at least 2 chars today; blocks obvious typos like "cc.c".
    let tld = labels.last().copied().unwrap_or_default();
    if tld.len() < 2 {
        return Err("server_name TLD is too short (min 2)");
    }

    for label in labels {
        if label.is_empty() {
            return Err("server_name contains an empty label");
        }
        if label.len() > 63 {
            return Err("server_name label is too long (max 63)");
        }
        let bytes = label.as_bytes();
        if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
            return Err("server_name labels must not start/end with '-'");
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("server_name labels must be alnum or '-'");
        }
    }

    Ok(())
}

fn validate_accepted_authority_host(host: &str) -> Result<(), &'static str> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("accepted_authority host is required");
    }
    if trimmed.len() > 253 {
        return Err("accepted_authority host is too long (max 253)");
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') {
        return Err("accepted_authority host must not start or end with a dot (.)");
    }
    if trimmed.contains("..") {
        return Err("accepted_authority host must not contain consecutive dots (..)");
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err("accepted_authority host must be a valid hostname");
    }

    for label in trimmed.split('.') {
        if label.is_empty() {
            return Err("accepted_authority host contains an empty label");
        }
        if label.len() > 63 {
            return Err("accepted_authority host label is too long (max 63)");
        }
        let bytes = label.as_bytes();
        if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
            return Err("accepted_authority host labels must not start/end with '-'");
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("accepted_authority host labels must be alnum or '-'");
        }
    }

    Ok(())
}

pub fn validate_reality_dest(dest: &str) -> Result<(), &'static str> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return Err("dest is required");
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        return Err("dest must not contain spaces");
    }
    let trimmed = trimmed.strip_prefix("tcp://").unwrap_or(trimmed);
    let trimmed = trimmed.strip_prefix("tcp:").unwrap_or(trimmed);
    if trimmed.contains('/') {
        return Err("dest must not include path (/)");
    }

    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        if addr.port() == 0 {
            return Err("dest port must be 1..65535");
        }
        return Ok(());
    }

    let (host, port) = trimmed
        .rsplit_once(':')
        .ok_or("dest must include port (:)")?;
    validate_reality_server_name(host)?;
    let port = port
        .parse::<u16>()
        .map_err(|_| "dest port must be 1..65535")?;
    if port == 0 {
        return Err("dest port must be 1..65535");
    }
    Ok(())
}

pub fn validate_canary_upstream(config: &CanaryUpstreamConfig) -> Result<(), &'static str> {
    let trimmed = config.url.trim();
    if trimmed.is_empty() {
        return Err("canary_upstream.url is required");
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        return Err("canary_upstream.url must not contain spaces");
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| "canary_upstream.url must be a URL")?;
    match url.scheme() {
        "http" | "https" => {}
        _ => return Err("canary_upstream.url must use http or https"),
    }
    if url.host_str().is_none() {
        return Err("canary_upstream.url must include host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("canary_upstream.url must not include credentials");
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err("canary_upstream.url must be an origin without path, query, or fragment");
    }
    if matches!(config.mode, CanaryUpstreamMode::H2c) && url.scheme() != "http" {
        return Err("canary_upstream.mode h2c requires http URL");
    }
    Ok(())
}

pub fn normalize_accepted_authority(authority: &str) -> Result<String, &'static str> {
    let trimmed = authority.trim();
    if trimmed.is_empty() {
        return Err("accepted_authority is required");
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        return Err("accepted_authority must not contain spaces");
    }
    if trimmed.contains("://") {
        return Err("accepted_authority must not include scheme (://)");
    }
    if trimmed.contains('/') {
        return Err("accepted_authority must not include path (/)");
    }
    if trimmed.contains('?') {
        return Err("accepted_authority must not include query (?)");
    }
    if trimmed.contains('#') {
        return Err("accepted_authority must not include fragment (#)");
    }

    let (host, parsed_port, bracketed_host) = if let Some(bracketed) = trimmed.strip_prefix('[') {
        let Some((host, rest)) = bracketed.split_once(']') else {
            return Err("accepted_authority IPv6 host must use [addr] or [addr]:port");
        };
        if rest.is_empty() {
            (host, 443, true)
        } else {
            let Some(port) = rest.strip_prefix(':') else {
                return Err("accepted_authority IPv6 host must use [addr] or [addr]:port");
            };
            let parsed_port = port
                .parse::<u16>()
                .map_err(|_| "accepted_authority port must be 1..65535")?;
            if parsed_port == 0 {
                return Err("accepted_authority port must be 1..65535");
            }
            (host, parsed_port, true)
        }
    } else {
        let Some((host, port)) = trimmed.rsplit_once(':') else {
            if trimmed.contains(':') {
                return Err("accepted_authority IPv6 host must use [addr] or [addr]:port");
            }
            return normalize_accepted_authority(&format!("{trimmed}:443"));
        };
        if host.contains(':') {
            return Err("accepted_authority IPv6 host must use [addr] or [addr]:port");
        }
        let parsed_port = port
            .parse::<u16>()
            .map_err(|_| "accepted_authority port must be 1..65535")?;
        if parsed_port == 0 {
            return Err("accepted_authority port must be 1..65535");
        }
        (host, parsed_port, false)
    };

    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(format!("[{}]:{parsed_port}", host.to_ascii_lowercase()));
    }
    if bracketed_host {
        return Err("accepted_authority bracketed host must be IPv6");
    }
    let normalized_host = host.strip_suffix('.').unwrap_or(host);
    if normalized_host.parse::<std::net::Ipv4Addr>().is_ok() {
        return Ok(format!("{normalized_host}:{parsed_port}"));
    }
    if normalized_host
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("accepted_authority must use a valid IPv4, hostname, or [ipv6]");
    }

    validate_accepted_authority_host(normalized_host)?;
    Ok(format!(
        "{}:{parsed_port}",
        normalized_host.to_ascii_lowercase()
    ))
}

pub fn normalize_accepted_authorities(
    authorities: &[String],
) -> Result<Vec<String>, (&str, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for authority in authorities {
        let normalized = normalize_accepted_authority(authority)
            .map_err(|reason| (reason, authority.clone()))?;
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
}

pub fn validate_short_id(short_id: &str) -> Result<(), &'static str> {
    if short_id.is_empty() {
        return Err("short_id must be non-empty");
    }
    if short_id.len() > 16 {
        return Err("short_id length must be <= 16");
    }
    if !short_id.len().is_multiple_of(2) {
        return Err("short_id length must be even");
    }
    if !short_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("short_id must be hex");
    }
    Ok(())
}

pub fn generate_short_id_16hex<R: RngCore + CryptoRng>(rng: &mut R) -> String {
    let mut bytes = [0u8; 8];
    rng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

pub fn rotate_short_ids_in_place<R: RngCore + CryptoRng>(
    short_ids: &mut Vec<String>,
    active_short_id: &mut String,
    rng: &mut R,
) -> RotateShortIdResult {
    let new_id = generate_short_id_16hex(rng);
    debug_assert!(validate_short_id(&new_id).is_ok());

    short_ids.push(new_id.clone());
    if short_ids.len() > 8 {
        let overflow = short_ids.len() - 8;
        short_ids.drain(0..overflow);
    }
    *active_short_id = new_id;

    RotateShortIdResult {
        active_short_id: active_short_id.clone(),
        short_ids: short_ids.clone(),
    }
}

pub fn generate_ss2022_psk_b64<R: RngCore + CryptoRng>(rng: &mut R) -> String {
    // Xray-core uses SagerNet's sing-shadowsocks, which decodes the SS2022 PSK with base64.StdEncoding
    // and requires 16 bytes for "2022-blake3-aes-128-gcm".
    // Ref: SagerNet/sing-shadowsocks `shadowaead_2022/service.go`.
    let mut key = [0u8; SS2022_PSK_LEN_BYTES_AES_128];
    rng.fill_bytes(&mut key);
    base64::engine::general_purpose::STANDARD.encode(key)
}

pub fn ss2022_password(server_psk_b64: &str, user_psk_b64: &str) -> String {
    format!("{server_psk_b64}:{user_psk_b64}")
}

pub fn parse_ss2022_psk_b64(psk_b64: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::STANDARD.decode(psk_b64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealityKeypair {
    pub private_key: String,
    pub public_key: String,
}

#[derive(Debug)]
pub enum RealityKeypairError {
    Base64(base64::DecodeError),
    InvalidLength { expected: usize, got: usize },
}

impl std::fmt::Display for RealityKeypairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Base64(e) => write!(f, "base64 decode error: {e}"),
            Self::InvalidLength { expected, got } => {
                write!(
                    f,
                    "invalid x25519 private key length: expected {expected}, got {got}"
                )
            }
        }
    }
}

impl std::error::Error for RealityKeypairError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Base64(e) => Some(e),
            Self::InvalidLength { .. } => None,
        }
    }
}

impl From<base64::DecodeError> for RealityKeypairError {
    fn from(value: base64::DecodeError) -> Self {
        Self::Base64(value)
    }
}

pub fn clamp_x25519_private_key_bytes(key: &mut [u8; REALITY_X25519_PRIVATE_KEY_LEN_BYTES]) {
    // https://cr.yp.to/ecdh.html (same algorithm used by Xray-core's `genCurve25519`)
    key[0] &= 248;
    key[31] &= 127;
    key[31] |= 64;
}

pub fn reality_keypair_from_private_key_b64url_nopad(
    private_key_b64url_nopad: &str,
) -> Result<RealityKeypair, RealityKeypairError> {
    let key_bytes =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(private_key_b64url_nopad)?;
    if key_bytes.len() != REALITY_X25519_PRIVATE_KEY_LEN_BYTES {
        return Err(RealityKeypairError::InvalidLength {
            expected: REALITY_X25519_PRIVATE_KEY_LEN_BYTES,
            got: key_bytes.len(),
        });
    }

    let mut key = [0u8; REALITY_X25519_PRIVATE_KEY_LEN_BYTES];
    key.copy_from_slice(&key_bytes);
    clamp_x25519_private_key_bytes(&mut key);

    let secret = x25519_dalek::StaticSecret::from(key);
    let public = x25519_dalek::PublicKey::from(&secret).to_bytes();

    Ok(RealityKeypair {
        private_key: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key),
        public_key: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public),
    })
}

pub fn generate_reality_keypair<R: RngCore + CryptoRng>(rng: &mut R) -> RealityKeypair {
    let mut key = [0u8; REALITY_X25519_PRIVATE_KEY_LEN_BYTES];
    rng.fill_bytes(&mut key);
    clamp_x25519_private_key_bytes(&mut key);
    let private_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key);
    reality_keypair_from_private_key_b64url_nopad(&private_key)
        .expect("generated key must be valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn short_id_validation_constraints() {
        assert!(validate_short_id("").is_err());
        assert!(validate_short_id("0").is_err()); // odd length
        assert!(validate_short_id("gg").is_err()); // non-hex
        assert!(validate_short_id("001122334455667788").is_err()); // > 16
        assert!(validate_short_id("00").is_ok());
        assert!(validate_short_id("0123456789abcdef").is_ok());
        assert!(validate_short_id("0123456789ABCDEF").is_ok());
    }

    #[test]
    fn short_id_rotation_keeps_capacity_and_updates_active() {
        let mut short_ids = vec!["00".to_string()];
        let mut active = "00".to_string();

        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        for _ in 0..16 {
            let out = rotate_short_ids_in_place(&mut short_ids, &mut active, &mut rng);
            assert_eq!(out.active_short_id, active);
            assert_eq!(out.short_ids, short_ids);
            assert!(validate_short_id(&active).is_ok());
            assert!(short_ids.len() <= 8);
            assert_eq!(active.len(), 16);
        }
        assert_eq!(short_ids.len(), 8);
    }

    #[test]
    fn ss2022_psk_is_base64_and_decodes_to_expected_length() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(2);
        let psk = generate_ss2022_psk_b64(&mut rng);
        let decoded = parse_ss2022_psk_b64(&psk).unwrap();
        assert_eq!(decoded.len(), SS2022_PSK_LEN_BYTES_AES_128);
    }

    #[test]
    fn ss2022_password_composition_is_server_colon_user() {
        let server = "server";
        let user = "user";
        assert_eq!(ss2022_password(server, user), "server:user");
    }

    #[test]
    fn mihomo_smux_defaults_and_bounds_are_stable() {
        assert_eq!(
            MihomoSmuxConfig::default(),
            MihomoSmuxConfig {
                enabled: true,
                max_connections: 4,
                min_streams: 4,
                only_tcp: true,
            }
        );
        assert!(MihomoSmuxConfig::default().validate().is_ok());
        assert!(
            MihomoSmuxConfig {
                max_connections: 0,
                ..MihomoSmuxConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            MihomoSmuxConfig {
                min_streams: 65,
                ..MihomoSmuxConfig::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn reality_dest_accepts_host_and_ip_socket_addresses() {
        assert!(validate_reality_dest("origin.example.test:443").is_ok());
        assert!(validate_reality_dest("203.0.113.10:443").is_ok());
        assert!(validate_reality_dest("[2001:db8::1]:443").is_ok());
        assert!(validate_reality_dest("tcp://203.0.113.10:443").is_ok());
    }

    #[test]
    fn reality_dest_rejects_missing_or_invalid_port() {
        assert!(validate_reality_dest("origin.example.test").is_err());
        assert!(validate_reality_dest("203.0.113.10").is_err());
        assert!(validate_reality_dest("[2001:db8::1]").is_err());
        assert!(validate_reality_dest("origin.example.test:0").is_err());
        assert!(validate_reality_dest("[2001:db8::1]:0").is_err());
    }

    #[test]
    fn canary_upstream_accepts_origin_urls_only() {
        let valid = CanaryUpstreamConfig {
            url: "https://backend.example.com:8443".to_string(),
            mode: CanaryUpstreamMode::Auto,
        };
        assert!(validate_canary_upstream(&valid).is_ok());

        for url in [
            "https://backend.example.com/app",
            "https://backend.example.com?fixed=1",
            "https://backend.example.com/#fragment",
        ] {
            let config = CanaryUpstreamConfig {
                url: url.to_string(),
                mode: CanaryUpstreamMode::Auto,
            };
            assert_eq!(
                validate_canary_upstream(&config),
                Err("canary_upstream.url must be an origin without path, query, or fragment")
            );
        }
    }

    #[test]
    fn accepted_authorities_normalize_case_ipv6_and_deduplicate() {
        let normalized = normalize_accepted_authorities(&[
            " Edge.Example.com. ".to_string(),
            "edge.example.com:443".to_string(),
            "LOCALHOST".to_string(),
            "[2001:DB8::1]".to_string(),
            "[2001:db8::1]:443".to_string(),
        ])
        .unwrap();

        assert_eq!(
            normalized,
            vec![
                "edge.example.com:443".to_string(),
                "localhost:443".to_string(),
                "[2001:db8::1]:443".to_string(),
            ]
        );
    }

    #[test]
    fn accepted_authorities_default_missing_port_to_443() {
        assert_eq!(
            normalize_accepted_authority("edge.example.com").unwrap(),
            "edge.example.com:443"
        );
        assert_eq!(
            normalize_accepted_authority("[2001:DB8::1]").unwrap(),
            "[2001:db8::1]:443"
        );
    }

    #[test]
    fn accepted_authorities_reject_invalid_shapes() {
        for raw in [
            "",
            "https://edge.example.com:443",
            "edge.example.com/path:443",
            "localhost:",
            "[edge.example.com]",
            "edge.example.com:0",
            "edge.example.com..:443",
            "999.999.999.999:443",
            "2001:db8::1:443",
            "[2001:db8::1]bad",
            "bad host:443",
        ] {
            assert!(
                normalize_accepted_authority(raw).is_err(),
                "expected {raw:?} to be rejected"
            );
        }
    }

    #[test]
    fn reality_public_key_is_deterministic_for_rfc7748_test_vector() {
        // RFC 7748, Section 6.1 test vector for X25519(a, 9).
        let private_key_hex = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
        let public_key_hex = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";

        let private_key_bytes = hex::decode(private_key_hex).unwrap();
        let public_key_bytes = hex::decode(public_key_hex).unwrap();
        assert_eq!(private_key_bytes.len(), 32);
        assert_eq!(public_key_bytes.len(), 32);

        let private_key_b64url =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(private_key_bytes);
        let expected_public_key_b64url =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public_key_bytes);

        let derived = reality_keypair_from_private_key_b64url_nopad(&private_key_b64url).unwrap();
        assert_eq!(derived.public_key, expected_public_key_b64url);
    }

    #[test]
    fn reality_key_format_is_base64url_nopad_and_expected_length() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        let kp = generate_reality_keypair(&mut rng);

        // 32 bytes base64url(no pad) is typically 43 chars.
        assert!(kp.private_key.len() >= 43);
        assert!(kp.private_key.len() <= 44);
        assert!(kp.public_key.len() >= 43);
        assert!(kp.public_key.len() <= 44);

        let priv_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&kp.private_key)
            .unwrap();
        let pub_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&kp.public_key)
            .unwrap();
        assert_eq!(priv_bytes.len(), 32);
        assert_eq!(pub_bytes.len(), 32);
    }
}
