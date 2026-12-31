use bytes::Bytes;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use uuid::Uuid;

pub const COMMAND_TCP: u8 = 1;
pub const COMMAND_XP_VLAN_MUX: u8 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlessRequest {
    pub user: Uuid,
    pub command: u8,
    pub destination: (String, u16),
    pub addons: Bytes,
}

pub fn is_authorized(request: &VlessRequest, users: &[Uuid]) -> bool {
    users.iter().any(|user| user == &request.user)
}

/// Resolves the authorized user for a request.
///
/// Authorization is by credential only; membership attribution happens later from
/// the listener's endpoint, so a user of another endpoint keeps working here.
pub fn authorized_user<'a, T>(request: &VlessRequest, users: &'a [(Uuid, T)]) -> Option<&'a T> {
    users
        .iter()
        .find(|(uuid, _)| *uuid == request.user)
        .map(|(_, user)| user)
}

pub fn encode_tcp_request(
    user: Uuid,
    destination: (&str, u16),
    addons: &[u8],
) -> Result<Vec<u8>, VlessRequestError> {
    if addons.len() > u8::MAX as usize {
        return Err(VlessRequestError::InvalidAddress);
    }
    let (host, port) = destination;
    let ip = host.parse::<IpAddr>().ok();
    let (address_type, address_bytes): (u8, Vec<u8>) = match ip {
        Some(IpAddr::V4(address)) => (1, address.octets().to_vec()),
        Some(IpAddr::V6(address)) => (3, address.octets().to_vec()),
        None => {
            if host.is_empty() || host.len() > u8::MAX as usize || host.contains(':') {
                return Err(VlessRequestError::InvalidAddress);
            }
            let mut bytes = Vec::with_capacity(host.len() + 1);
            bytes.push(host.len() as u8);
            bytes.extend_from_slice(host.as_bytes());
            (2, bytes)
        }
    };
    let mut output = Vec::with_capacity(24 + addons.len() + address_bytes.len());
    // Xray VLESS uses protocol version 0 for the request/response header.
    output.push(0);
    output.extend_from_slice(user.as_bytes());
    output.push(addons.len() as u8);
    output.extend_from_slice(addons);
    output.push(COMMAND_TCP);
    output.extend_from_slice(&port.to_be_bytes());
    output.push(address_type);
    output.extend_from_slice(&address_bytes);
    Ok(output)
}

pub fn encode_vlan_request(
    user: Uuid,
    vlan_id: &str,
    addons: &[u8],
) -> Result<Vec<u8>, VlessRequestError> {
    if addons.len() > u8::MAX as usize {
        return Err(VlessRequestError::InvalidAddress);
    }
    if crate::vlan_wire::validate_vlan_id(vlan_id).is_err() {
        return Err(VlessRequestError::InvalidAddress);
    }
    let mut output = Vec::with_capacity(23 + addons.len() + vlan_id.len());
    output.push(0);
    output.extend_from_slice(user.as_bytes());
    output.push(addons.len() as u8);
    output.extend_from_slice(addons);
    output.push(COMMAND_XP_VLAN_MUX);
    output.extend_from_slice(&0u16.to_be_bytes());
    output.push(2);
    output.push(vlan_id.len() as u8);
    output.extend_from_slice(vlan_id.as_bytes());
    Ok(output)
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VlessRequestError {
    #[error("request is truncated")]
    Truncated,
    #[error("unsupported VLESS version {0}")]
    UnsupportedVersion(u8),
    #[error("invalid UUID")]
    InvalidUuid,
    #[error("unsupported command {0}")]
    UnsupportedCommand(u8),
    #[error("invalid address")]
    InvalidAddress,
}

pub fn decode_request(input: &[u8]) -> Result<(VlessRequest, usize), VlessRequestError> {
    if input.len() < 1 + 16 + 1 + 1 + 2 + 1 {
        return Err(VlessRequestError::Truncated);
    }
    if input[0] != 0 {
        return Err(VlessRequestError::UnsupportedVersion(input[0]));
    }
    let user = Uuid::from_slice(&input[1..17]).map_err(|_| VlessRequestError::InvalidUuid)?;
    let addon_len = input[17] as usize;
    let addon_end = 18usize
        .checked_add(addon_len)
        .ok_or(VlessRequestError::Truncated)?;
    if input.len() < addon_end + 4 {
        return Err(VlessRequestError::Truncated);
    }
    let command = input[addon_end];
    if command != COMMAND_TCP && command != COMMAND_XP_VLAN_MUX {
        return Err(VlessRequestError::UnsupportedCommand(command));
    }
    let port = u16::from_be_bytes([input[addon_end + 1], input[addon_end + 2]]);
    let address_type = input[addon_end + 3];
    if command == COMMAND_XP_VLAN_MUX && (port != 0 || address_type != 2) {
        return Err(VlessRequestError::InvalidAddress);
    }
    let mut cursor = addon_end + 4;
    let address = match address_type {
        1 => {
            if input.len() < cursor + 4 {
                return Err(VlessRequestError::Truncated);
            }
            let ip = Ipv4Addr::new(
                input[cursor],
                input[cursor + 1],
                input[cursor + 2],
                input[cursor + 3],
            );
            cursor += 4;
            IpAddr::V4(ip).to_string()
        }
        2 => {
            if input.len() < cursor + 1 {
                return Err(VlessRequestError::Truncated);
            }
            let len = input[cursor] as usize;
            cursor += 1;
            if input.len() < cursor + len {
                return Err(VlessRequestError::Truncated);
            }
            let host = std::str::from_utf8(&input[cursor..cursor + len])
                .map_err(|_| VlessRequestError::InvalidAddress)?
                .to_string();
            cursor += len;
            if command == COMMAND_XP_VLAN_MUX && crate::vlan_wire::validate_vlan_id(&host).is_err()
            {
                return Err(VlessRequestError::InvalidAddress);
            }
            host
        }
        3 => {
            if input.len() < cursor + 16 {
                return Err(VlessRequestError::Truncated);
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&input[cursor..cursor + 16]);
            cursor += 16;
            IpAddr::V6(Ipv6Addr::from(octets)).to_string()
        }
        _ => return Err(VlessRequestError::InvalidAddress),
    };
    Ok((
        VlessRequest {
            user,
            command,
            destination: (address, port),
            addons: Bytes::copy_from_slice(&input[18..addon_end]),
        },
        cursor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_domain_request() {
        let uuid = Uuid::nil();
        let mut input = vec![0];
        input.extend_from_slice(uuid.as_bytes());
        input.extend_from_slice(&[0, 1, 0x01, 0xbb, 2, 11]);
        input.extend_from_slice(b"example.com");
        let (request, used) = decode_request(&input).unwrap();
        assert_eq!(request.destination, ("example.com".into(), 443));
        assert_eq!(used, input.len());
    }

    #[test]
    fn encodes_and_decodes_ipv6_request() {
        let encoded = encode_tcp_request(Uuid::nil(), ("2001:db8::1", 443), &[]).unwrap();
        let (request, used) = decode_request(&encoded).unwrap();
        assert_eq!(request.destination, ("2001:db8::1".into(), 443));
        assert_eq!(used, encoded.len());
    }

    #[test]
    fn authorized_user_returns_the_matching_identity() {
        let user = Uuid::from_u128(7);
        let mut input = vec![0];
        input.extend_from_slice(user.as_bytes());
        input.extend_from_slice(&[0, 1, 0x01, 0xbb, 2, 11]);
        input.extend_from_slice(b"example.com");
        let (request, _) = decode_request(&input).unwrap();

        let users = vec![(Uuid::from_u128(1), "user-a"), (user, "user-b")];
        assert_eq!(authorized_user(&request, &users), Some(&"user-b"));

        let unknown = vec![(Uuid::from_u128(1), "user-a")];
        assert_eq!(authorized_user(&request, &unknown), None);
    }

    #[test]
    fn encodes_and_validates_vlan_request() {
        let user = Uuid::from_u128(9);
        let encoded = encode_vlan_request(user, "home_lan-1", &[]).unwrap();
        let (request, used) = decode_request(&encoded).unwrap();
        assert_eq!(request.command, COMMAND_XP_VLAN_MUX);
        assert_eq!(request.destination, ("home_lan-1".into(), 0));
        assert_eq!(used, encoded.len());

        // Non-zero port must be rejected for XP_VLAN_MUX.
        let mut bad_port = encoded.clone();
        bad_port[19] = 0;
        bad_port[20] = 80;
        assert_eq!(
            decode_request(&bad_port),
            Err(VlessRequestError::InvalidAddress)
        );

        // Non-domain address type must be rejected for XP_VLAN_MUX.
        let mut bad_type = vec![0];
        bad_type.extend_from_slice(user.as_bytes());
        bad_type.extend_from_slice(&[0, COMMAND_XP_VLAN_MUX, 0, 0, 1, 10, 0, 0, 1]);
        assert_eq!(
            decode_request(&bad_type),
            Err(VlessRequestError::InvalidAddress)
        );

        // Invalid vlan_id syntax must be rejected.
        assert_eq!(
            encode_vlan_request(user, "Bad/ID", &[]),
            Err(VlessRequestError::InvalidAddress)
        );
    }
}
