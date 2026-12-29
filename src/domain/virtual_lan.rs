//! Domain types and pure validation helpers for hub-relayed Virtual LANs.

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use serde::{Deserialize, Serialize};

pub const DEFAULT_VIRTUAL_LAN_PAYLOAD_MTU: u16 = 1380;
pub const MIN_VIRTUAL_LAN_PAYLOAD_MTU: u16 = 1280;
pub const MAX_VIRTUAL_LAN_PAYLOAD_MTU: u16 = 1400;
pub const MAX_VIRTUAL_LANS_PER_HUB: usize = 16;
pub const MAX_PEERS_PER_VIRTUAL_LAN: usize = 64;
pub const MAX_EXPORTED_SUBNETS_PER_PEER: usize = 16;
pub const MAX_VIRTUAL_IPV4_PREFIX: u8 = 29;
pub const MAX_VIRTUAL_IPV6_PREFIX: u8 = 120;
pub const PEER_PUBLIC_KEY_B64_LEN: usize = 43;

pub fn default_virtual_lan_payload_mtu() -> u16 {
    DEFAULT_VIRTUAL_LAN_PAYLOAD_MTU
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExportedSubnetSnatMode {
    #[default]
    Masquerade,
    PreserveSource,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportedSubnet {
    pub cidr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub snat_mode: ExportedSubnetSnatMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualLan {
    pub vlan_id: String,
    pub name: String,
    #[serde(default)]
    pub virtual_ipv4_cidr: Option<String>,
    #[serde(default)]
    pub virtual_ipv6_cidr: Option<String>,
    pub hub_node_id: String,
    #[serde(default = "default_virtual_lan_payload_mtu")]
    pub payload_mtu: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualLanPeer {
    pub peer_id: String,
    pub vlan_id: String,
    pub user_id: String,
    pub public_key: String,
    pub name: String,
    #[serde(default)]
    pub virtual_ipv4: Option<String>,
    #[serde(default)]
    pub virtual_ipv6: Option<String>,
    #[serde(default)]
    pub exported_subnets: Vec<ExportedSubnet>,
}

/// Validates `[a-z0-9][a-z0-9_-]{0,63}` ASCII Virtual LAN identifier.
pub fn validate_vlan_id(vlan_id: &str) -> Result<(), String> {
    let bytes = vlan_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err("vlan_id must be 1..=64 ASCII characters".to_string());
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err("vlan_id must start with [a-z0-9]".to_string());
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err("vlan_id may only contain [a-z0-9_-]".to_string());
    }
    Ok(())
}

/// Validates canonical 32-byte raw Ed25519 public key encoded as unpadded base64url.
pub fn validate_peer_public_key(public_key: &str) -> Result<[u8; 32], String> {
    if public_key.len() != PEER_PUBLIC_KEY_B64_LEN || !public_key.is_ascii() {
        return Err("public_key must be 43-character unpadded base64url".to_string());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(public_key)
        .map_err(|_| "public_key is not valid unpadded base64url".to_string())?;
    let bytes: [u8; 32] = decoded
        .try_into()
        .map_err(|_| "public_key must decode to exactly 32 bytes".to_string())?;
    if URL_SAFE_NO_PAD.encode(bytes) != public_key {
        return Err("public_key is not canonically encoded base64url".to_string());
    }
    Ok(bytes)
}

pub fn validate_payload_mtu(payload_mtu: u16) -> Result<(), String> {
    if !(MIN_VIRTUAL_LAN_PAYLOAD_MTU..=MAX_VIRTUAL_LAN_PAYLOAD_MTU).contains(&payload_mtu) {
        return Err(format!(
            "payload_mtu must be in {MIN_VIRTUAL_LAN_PAYLOAD_MTU}..={MAX_VIRTUAL_LAN_PAYLOAD_MTU}"
        ));
    }
    Ok(())
}

pub fn ipv4_nets_overlap(a: Ipv4Net, b: Ipv4Net) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

pub fn ipv6_nets_overlap(a: Ipv6Net, b: Ipv6Net) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

pub fn ip_nets_overlap(a: IpNet, b: IpNet) -> bool {
    match (a, b) {
        (IpNet::V4(a), IpNet::V4(b)) => ipv4_nets_overlap(a, b),
        (IpNet::V6(a), IpNet::V6(b)) => ipv6_nets_overlap(a, b),
        _ => false,
    }
}

fn forbidden_ipv4_nets() -> [Ipv4Net; 5] {
    [
        "0.0.0.0/8".parse().expect("valid"),
        "127.0.0.0/8".parse().expect("valid"),
        "169.254.0.0/16".parse().expect("valid"),
        "224.0.0.0/4".parse().expect("valid"),
        "240.0.0.0/4".parse().expect("valid"),
    ]
}

fn forbidden_ipv6_nets() -> [Ipv6Net; 4] {
    [
        "::/128".parse().expect("valid"),
        "::1/128".parse().expect("valid"),
        "fe80::/10".parse().expect("valid"),
        "ff00::/8".parse().expect("valid"),
    ]
}

pub fn parse_virtual_ipv4_cidr(raw: &str) -> Result<Ipv4Net, String> {
    let net: Ipv4Net = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid virtual_ipv4_cidr: {raw}"))?;
    if net.prefix_len() == 0 || net.prefix_len() > MAX_VIRTUAL_IPV4_PREFIX {
        return Err(format!(
            "virtual_ipv4_cidr prefix must be 1..={MAX_VIRTUAL_IPV4_PREFIX}: {raw}"
        ));
    }
    if net.addr() != net.network() {
        return Err(format!("virtual_ipv4_cidr must have zero host bits: {raw}"));
    }
    for forbidden in forbidden_ipv4_nets() {
        if ipv4_nets_overlap(net, forbidden) {
            return Err(format!(
                "virtual_ipv4_cidr overlaps forbidden range {forbidden}: {raw}"
            ));
        }
    }
    Ok(net)
}

pub fn parse_virtual_ipv6_cidr(raw: &str) -> Result<Ipv6Net, String> {
    let net: Ipv6Net = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid virtual_ipv6_cidr: {raw}"))?;
    if net.prefix_len() == 0 || net.prefix_len() > MAX_VIRTUAL_IPV6_PREFIX {
        return Err(format!(
            "virtual_ipv6_cidr prefix must be 1..={MAX_VIRTUAL_IPV6_PREFIX}: {raw}"
        ));
    }
    if net.addr() != net.network() {
        return Err(format!("virtual_ipv6_cidr must have zero host bits: {raw}"));
    }
    for forbidden in forbidden_ipv6_nets() {
        if ipv6_nets_overlap(net, forbidden) {
            return Err(format!(
                "virtual_ipv6_cidr overlaps forbidden range {forbidden}: {raw}"
            ));
        }
    }
    Ok(net)
}

pub fn parse_exported_subnet_cidr(raw: &str) -> Result<IpNet, String> {
    let net: IpNet = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid exported subnet cidr: {raw}"))?;
    match net {
        IpNet::V4(v4) => {
            if v4.prefix_len() == 0 {
                return Err("exported subnet must not be 0.0.0.0/0".to_string());
            }
            if v4.addr() != v4.network() {
                return Err(format!("exported subnet must have zero host bits: {raw}"));
            }
            let forbidden: [Ipv4Net; 5] = [
                "0.0.0.0/8".parse().expect("valid"),
                "127.0.0.0/8".parse().expect("valid"),
                "169.254.0.0/16".parse().expect("valid"),
                "224.0.0.0/4".parse().expect("valid"),
                "255.255.255.255/32".parse().expect("valid"),
            ];
            for range in forbidden {
                if ipv4_nets_overlap(v4, range) {
                    return Err(format!(
                        "exported subnet overlaps forbidden range {range}: {raw}"
                    ));
                }
            }
        }
        IpNet::V6(v6) => {
            if v6.prefix_len() == 0 {
                return Err("exported subnet must not be ::/0".to_string());
            }
            if v6.addr() != v6.network() {
                return Err(format!("exported subnet must have zero host bits: {raw}"));
            }
            for range in forbidden_ipv6_nets() {
                if ipv6_nets_overlap(v6, range) {
                    return Err(format!(
                        "exported subnet overlaps forbidden range {range}: {raw}"
                    ));
                }
            }
        }
    }
    Ok(net)
}

/// Validates a usable host IPv4 address strictly inside `net` (excluding network/broadcast).
pub fn is_usable_ipv4_host(net: Ipv4Net, ip: Ipv4Addr) -> bool {
    let value = u32::from(ip);
    value > u32::from(net.network()) && value < u32::from(net.broadcast())
}

/// Validates a usable host IPv6 address inside `net` (excluding subnet-router anycast).
pub fn is_usable_ipv6_host(net: Ipv6Net, ip: Ipv6Addr) -> bool {
    let value = u128::from(ip);
    value > u128::from(net.network()) && value <= u128::from(net.broadcast())
}

pub fn allocate_lowest_ipv4(net: Ipv4Net, used: &BTreeSet<Ipv4Addr>) -> Option<Ipv4Addr> {
    let start = u32::from(net.network()).checked_add(1)?;
    let end = u32::from(net.broadcast());
    let mut candidate = start;
    while candidate < end {
        let addr = Ipv4Addr::from(candidate);
        if !used.contains(&addr) {
            return Some(addr);
        }
        candidate = candidate.checked_add(1)?;
    }
    None
}

pub fn allocate_lowest_ipv6(net: Ipv6Net, used: &BTreeSet<Ipv6Addr>) -> Option<Ipv6Addr> {
    let start = u128::from(net.network()).checked_add(1)?;
    let end = u128::from(net.broadcast());
    let mut candidate = start;
    while candidate <= end {
        let addr = Ipv6Addr::from(candidate);
        if !used.contains(&addr) {
            return Some(addr);
        }
        candidate = candidate.checked_add(1)?;
    }
    None
}

pub fn ip_addr_in_net(ip: IpAddr, net: IpNet) -> bool {
    net.contains(&ip)
}
