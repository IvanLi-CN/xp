//! Virtual LAN forwarding-table snapshot types and validation for protocol v5.

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr},
};

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use serde::{Deserialize, Serialize};

use crate::{
    vlan_auth::decode_key_b64,
    vlan_wire::{VLAN_MAX_PAYLOAD_MTU, VLAN_MIN_PAYLOAD_MTU, validate_vlan_id},
};

pub const MAX_VIRTUAL_LANS_PER_HUB: usize = 16;
pub const MAX_PEERS_PER_VIRTUAL_LAN: usize = 64;
pub const MAX_EXPORTED_SUBNETS_PER_PEER: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualLanSnapshot {
    pub vlan_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv4_cidr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv6_cidr: Option<String>,
    pub payload_mtu: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<VirtualLanPeerSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualLanPeerSnapshot {
    pub peer_id: String,
    pub user_id: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv4: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv6: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exported_subnets: Vec<String>,
}

fn nets_overlap(a: IpNet, b: IpNet) -> bool {
    match (a, b) {
        (IpNet::V4(a), IpNet::V4(b)) => a.contains(&b.network()) || b.contains(&a.network()),
        (IpNet::V6(a), IpNet::V6(b)) => a.contains(&b.network()) || b.contains(&a.network()),
        _ => false,
    }
}

fn parse_virtual_v4(raw: &str) -> Result<Ipv4Net, String> {
    let net: Ipv4Net = raw
        .parse()
        .map_err(|_| format!("invalid virtual_ipv4_cidr: {raw}"))?;
    if net.prefix_len() == 0 || net.prefix_len() > 29 || net.addr() != net.network() {
        return Err(format!("invalid virtual_ipv4_cidr: {raw}"));
    }
    let forbidden = [
        "0.0.0.0/8",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "224.0.0.0/4",
        "240.0.0.0/4",
    ];
    for range in forbidden {
        let range: Ipv4Net = range.parse().expect("valid");
        if nets_overlap(IpNet::V4(net), IpNet::V4(range)) {
            return Err(format!("virtual_ipv4_cidr overlaps {range}: {raw}"));
        }
    }
    Ok(net)
}

fn parse_virtual_v6(raw: &str) -> Result<Ipv6Net, String> {
    let net: Ipv6Net = raw
        .parse()
        .map_err(|_| format!("invalid virtual_ipv6_cidr: {raw}"))?;
    if net.prefix_len() == 0 || net.prefix_len() > 120 || net.addr() != net.network() {
        return Err(format!("invalid virtual_ipv6_cidr: {raw}"));
    }
    let forbidden = ["::/128", "::1/128", "fe80::/10", "ff00::/8"];
    for range in forbidden {
        let range: Ipv6Net = range.parse().expect("valid");
        if nets_overlap(IpNet::V6(net), IpNet::V6(range)) {
            return Err(format!("virtual_ipv6_cidr overlaps {range}: {raw}"));
        }
    }
    Ok(net)
}

fn parse_exported(raw: &str) -> Result<IpNet, String> {
    let net: IpNet = raw
        .parse()
        .map_err(|_| format!("invalid exported subnet CIDR: {raw}"))?;
    if net.prefix_len() == 0 || net.addr() != net.network() {
        return Err(format!("invalid exported subnet CIDR: {raw}"));
    }
    match net {
        IpNet::V4(v4) => {
            let forbidden = [
                "0.0.0.0/8",
                "127.0.0.0/8",
                "169.254.0.0/16",
                "224.0.0.0/4",
                "255.255.255.255/32",
            ];
            for range in forbidden {
                let range: Ipv4Net = range.parse().expect("valid");
                if nets_overlap(IpNet::V4(v4), IpNet::V4(range)) {
                    return Err(format!("exported subnet overlaps {range}: {raw}"));
                }
            }
        }
        IpNet::V6(v6) => {
            let forbidden = ["::/128", "::1/128", "fe80::/10", "ff00::/8"];
            for range in forbidden {
                let range: Ipv6Net = range.parse().expect("valid");
                if nets_overlap(IpNet::V6(v6), IpNet::V6(range)) {
                    return Err(format!("exported subnet overlaps {range}: {raw}"));
                }
            }
        }
    }
    Ok(net)
}

/// Validates Hub Virtual LAN snapshots without requiring peer `user_id` to remain
/// in `memberships`, so quota-banned peers stay distinguishable from revoked peers.
pub fn validate_virtual_lans(
    cluster_id: &str,
    node_id: &str,
    virtual_lans: &[VirtualLanSnapshot],
) -> Result<(), String> {
    if virtual_lans.is_empty() {
        return Ok(());
    }
    if cluster_id.is_empty() || node_id.is_empty() {
        return Err("virtual_lans require non-empty cluster_id and node_id".to_string());
    }
    if virtual_lans.len() > MAX_VIRTUAL_LANS_PER_HUB {
        return Err(format!(
            "virtual_lans exceeds Hub limit {MAX_VIRTUAL_LANS_PER_HUB}"
        ));
    }
    let mut seen_vlan_ids = BTreeSet::new();
    for vlan in virtual_lans {
        validate_vlan_id(&vlan.vlan_id)?;
        if !seen_vlan_ids.insert(vlan.vlan_id.as_str()) {
            return Err(format!("duplicate virtual LAN id: {}", vlan.vlan_id));
        }
        if !(VLAN_MIN_PAYLOAD_MTU..=VLAN_MAX_PAYLOAD_MTU).contains(&vlan.payload_mtu) {
            return Err(format!(
                "virtual LAN {} payload_mtu {} out of range",
                vlan.vlan_id, vlan.payload_mtu
            ));
        }
        let v4_pool = vlan
            .virtual_ipv4_cidr
            .as_deref()
            .map(parse_virtual_v4)
            .transpose()?;
        let v6_pool = vlan
            .virtual_ipv6_cidr
            .as_deref()
            .map(parse_virtual_v6)
            .transpose()?;
        if v4_pool.is_none() && v6_pool.is_none() {
            return Err(format!(
                "virtual LAN {} must configure at least one virtual CIDR",
                vlan.vlan_id
            ));
        }
        if vlan.peers.len() > MAX_PEERS_PER_VIRTUAL_LAN {
            return Err(format!(
                "virtual LAN {} exceeds peer limit {MAX_PEERS_PER_VIRTUAL_LAN}",
                vlan.vlan_id
            ));
        }
        let mut seen_peer_ids = BTreeSet::new();
        let mut seen_keys = BTreeSet::new();
        let mut seen_v4 = BTreeSet::new();
        let mut seen_v6 = BTreeSet::new();
        let mut all_exported: Vec<IpNet> = Vec::new();
        for peer in &vlan.peers {
            if peer.peer_id.is_empty() || !seen_peer_ids.insert(peer.peer_id.as_str()) {
                return Err(format!("invalid or duplicate peer_id: {}", peer.peer_id));
            }
            if peer.user_id.is_empty() {
                return Err(format!("peer {} requires non-empty user_id", peer.peer_id));
            }
            let key = decode_key_b64(&peer.public_key)
                .map_err(|error| format!("peer {} invalid public_key: {error}", peer.peer_id))?;
            if !seen_keys.insert(key) {
                return Err(format!("duplicate public_key in vlan {}", vlan.vlan_id));
            }
            match (v4_pool, peer.virtual_ipv4.as_deref()) {
                (Some(pool), Some(raw)) => {
                    let ip: Ipv4Addr = raw
                        .parse()
                        .map_err(|_| format!("invalid virtual_ipv4: {raw}"))?;
                    let value = u32::from(ip);
                    if value <= u32::from(pool.network()) || value >= u32::from(pool.broadcast()) {
                        return Err(format!("virtual_ipv4 {ip} outside usable range of {pool}"));
                    }
                    if !seen_v4.insert(ip) {
                        return Err(format!("duplicate virtual_ipv4 {ip} in {}", vlan.vlan_id));
                    }
                }
                (None, None) => {}
                _ => {
                    return Err(format!(
                        "peer {} virtual_ipv4 must match VLAN IPv4 pool",
                        peer.peer_id
                    ));
                }
            }
            match (v6_pool, peer.virtual_ipv6.as_deref()) {
                (Some(pool), Some(raw)) => {
                    let ip: Ipv6Addr = raw
                        .parse()
                        .map_err(|_| format!("invalid virtual_ipv6: {raw}"))?;
                    let value = u128::from(ip);
                    if value <= u128::from(pool.network()) || value > u128::from(pool.broadcast()) {
                        return Err(format!("virtual_ipv6 {ip} outside usable range of {pool}"));
                    }
                    if !seen_v6.insert(ip) {
                        return Err(format!("duplicate virtual_ipv6 {ip} in {}", vlan.vlan_id));
                    }
                }
                (None, None) => {}
                _ => {
                    return Err(format!(
                        "peer {} virtual_ipv6 must match VLAN IPv6 pool",
                        peer.peer_id
                    ));
                }
            }
            if peer.exported_subnets.len() > MAX_EXPORTED_SUBNETS_PER_PEER {
                return Err(format!(
                    "peer {} exceeds exported subnet limit {MAX_EXPORTED_SUBNETS_PER_PEER}",
                    peer.peer_id
                ));
            }
            for raw in &peer.exported_subnets {
                let net = parse_exported(raw)?;
                match net {
                    IpNet::V4(_) if v4_pool.is_none() => {
                        return Err(format!("exported subnet {raw} lacks IPv4 virtual pool"));
                    }
                    IpNet::V6(_) if v6_pool.is_none() => {
                        return Err(format!("exported subnet {raw} lacks IPv6 virtual pool"));
                    }
                    _ => {}
                }
                if let Some(pool) = v4_pool
                    && nets_overlap(net, IpNet::V4(pool))
                {
                    return Err(format!(
                        "exported subnet {raw} overlaps virtual pool {pool}"
                    ));
                }
                if let Some(pool) = v6_pool
                    && nets_overlap(net, IpNet::V6(pool))
                {
                    return Err(format!(
                        "exported subnet {raw} overlaps virtual pool {pool}"
                    ));
                }
                if all_exported
                    .iter()
                    .any(|existing| nets_overlap(*existing, net))
                {
                    return Err(format!(
                        "overlapping exported subnet {raw} in vlan {}",
                        vlan.vlan_id
                    ));
                }
                all_exported.push(net);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vlan_auth::{encode_key_b64, generate_seed, public_key_from_seed};

    fn peer(id: &str, user: &str, v4: &str, exported: Vec<&str>) -> VirtualLanPeerSnapshot {
        let seed = generate_seed().unwrap();
        let pk = public_key_from_seed(&seed).unwrap();
        VirtualLanPeerSnapshot {
            peer_id: id.into(),
            user_id: user.into(),
            public_key: encode_key_b64(&pk),
            virtual_ipv4: Some(v4.into()),
            virtual_ipv6: None,
            exported_subnets: exported.into_iter().map(Into::into).collect(),
        }
    }

    #[test]
    fn validates_vlan_table_and_rejects_overlaps_and_bad_limits() {
        let valid = vec![VirtualLanSnapshot {
            vlan_id: "home".into(),
            virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
            virtual_ipv6_cidr: None,
            payload_mtu: 1380,
            peers: vec![
                peer("p1", "u1", "100.64.10.1", vec!["192.168.31.0/24"]),
                peer("p2", "u2", "100.64.10.2", vec!["10.20.0.0/16"]),
            ],
        }];
        assert!(validate_virtual_lans("c1", "n1", &valid).is_ok());
        assert!(validate_virtual_lans("", "n1", &valid).is_err());

        let mut overlap = valid.clone();
        overlap[0].peers[1].exported_subnets = vec!["192.168.31.128/25".into()];
        assert!(validate_virtual_lans("c1", "n1", &overlap).is_err());

        let mut pool_overlap = valid.clone();
        pool_overlap[0].peers[0].exported_subnets = vec!["100.64.10.0/25".into()];
        assert!(validate_virtual_lans("c1", "n1", &pool_overlap).is_err());

        let mut family_mismatch = valid.clone();
        family_mismatch[0].peers[0].exported_subnets = vec!["fd00:1::/64".into()];
        assert!(validate_virtual_lans("c1", "n1", &family_mismatch).is_err());

        let mut bad_mtu = valid.clone();
        bad_mtu[0].payload_mtu = 1279;
        assert!(validate_virtual_lans("c1", "n1", &bad_mtu).is_err());
    }
}
