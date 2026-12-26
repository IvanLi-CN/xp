//! Share-URI helpers used by the subscription importer.

use anyhow::{Context, Result};
use std::fmt::Write as _;

/// Joins a host and port. A profile spells IPv6 bare, so the port would otherwise attach to
/// the last hextet; share links already carry the brackets and pass through unchanged.
pub(crate) fn host_port(host: &str, port: u16) -> String {
    match host.parse::<std::net::Ipv6Addr>() {
        Ok(_) => format!("[{host}]:{port}"),
        Err(_) => format!("{host}:{port}"),
    }
}

pub(crate) fn decode_userinfo(username: &str, password: Option<&str>) -> Result<String> {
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
/// `form_urlencoded` is the wrong codec for a component: it maps `+` to a space and returns
/// only the first `key=value` pair, which corrupts a PSK and truncates a fragment at `&` or `=`.
pub(crate) fn percent_decode(value: &str) -> String {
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

/// Rejects material the core would fail to parse at `Prepare`, so one bad entry cannot take
/// the whole import down with it.
pub(crate) fn require_uuid(uuid: &str) -> Result<(), String> {
    uuid::Uuid::parse_str(uuid)
        .map(|_| ())
        .map_err(|_| "uuid is not a uuid".to_owned())
}

/// Stable short id derived from the endpoint identity and its position in the import.
pub(crate) fn endpoint_id(name: &str, address: &str, ordinal: usize) -> String {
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
