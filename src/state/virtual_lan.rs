//! Raft state machine transitions and invariants for Virtual LAN topology and peers.

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr},
};

use ipnet::{IpNet, Ipv4Net, Ipv6Net};

use super::{
    DesiredStateApplyResult, DesiredStateCommand, PersistedState, StoreError, membership_operation,
};
use crate::{
    domain::{
        DomainError, Endpoint, EndpointKind, ExportedSubnet, MAX_EXPORTED_SUBNETS_PER_PEER,
        MAX_PEERS_PER_VIRTUAL_LAN, MAX_VIRTUAL_LANS_PER_HUB, Node, VirtualLan, VirtualLanPeer,
        allocate_lowest_ipv4, allocate_lowest_ipv6, ip_nets_overlap, ipv4_nets_overlap,
        ipv6_nets_overlap, is_usable_ipv4_host, is_usable_ipv6_host, parse_exported_subnet_cidr,
        parse_virtual_ipv4_cidr, parse_virtual_ipv6_cidr, validate_payload_mtu,
        validate_peer_public_key, validate_vlan_id,
    },
    protocol::{Hysteria2EndpointMeta, VlessRealityTransport, VlessRealityVisionTcpEndpointMeta},
};

const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Returns protocol priority (`Some(0)` XHTTP, `Some(1)` Hysteria2) when `endpoint` on `node`
/// can carry Virtual LAN mux streams, or `None` if unsupported or missing dial host/pin.
pub(crate) fn endpoint_is_vlan_hub_compatible(endpoint: &Endpoint, node: &Node) -> Option<u8> {
    match endpoint.kind {
        EndpointKind::VlessRealityVisionTcp => {
            let meta: VlessRealityVisionTcpEndpointMeta =
                serde_json::from_value(endpoint.meta.clone()).ok()?;
            if meta.transport != VlessRealityTransport::Xhttp
                || meta.reality.server_names.is_empty()
                || meta.active_short_id.is_empty()
                || node.access_host.trim().is_empty()
            {
                return None;
            }
            Some(0)
        }
        EndpointKind::Hysteria2 => {
            let meta: Hysteria2EndpointMeta = serde_json::from_value(endpoint.meta.clone()).ok()?;
            let host = meta.advertise_host.as_deref().unwrap_or(&node.access_host);
            if host.trim().is_empty() {
                return None;
            }
            if crate::subscription::hysteria2_pin(&meta, endpoint).is_err() {
                return None;
            }
            Some(1)
        }
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => None,
    }
}

pub(crate) fn user_has_compatible_hub_membership(
    state: &PersistedState,
    user_id: &str,
    hub_node_id: &str,
) -> bool {
    let Some(node) = state.nodes.get(hub_node_id) else {
        return false;
    };
    state
        .node_user_endpoint_memberships
        .iter()
        .filter(|m| m.user_id == user_id && m.node_id == hub_node_id)
        .any(|m| {
            state
                .endpoints
                .get(&m.endpoint_id)
                .is_some_and(|ep| endpoint_is_vlan_hub_compatible(ep, node).is_some())
        })
}

pub(super) fn assigned_vlan_for_hub<'a>(
    state: &'a PersistedState,
    node_id: &str,
) -> Option<&'a str> {
    state
        .virtual_lans
        .values()
        .find(|vlan| vlan.hub_node_id == node_id)
        .map(|vlan| vlan.vlan_id.as_str())
}

pub(super) fn apply_command(
    state: &mut PersistedState,
    command: &DesiredStateCommand,
) -> Option<Result<DesiredStateApplyResult, StoreError>> {
    match command {
        DesiredStateCommand::CreateVirtualLan { vlan } => Some(apply_create_vlan(state, vlan)),
        DesiredStateCommand::PatchVirtualLan {
            vlan_id,
            name,
            payload_mtu,
            hub_node_id,
            virtual_ipv4_cidr,
            virtual_ipv6_cidr,
        } => Some(apply_patch_vlan(
            state,
            vlan_id,
            name.as_deref(),
            *payload_mtu,
            hub_node_id.as_deref(),
            virtual_ipv4_cidr.as_deref(),
            virtual_ipv6_cidr.as_deref(),
        )),
        DesiredStateCommand::DeleteVirtualLan { vlan_id } => {
            let deleted = state.virtual_lans.remove(vlan_id).is_some();
            if deleted {
                state.virtual_lan_peers.retain(|_, p| p.vlan_id != *vlan_id);
            }
            Some(Ok(DesiredStateApplyResult::VirtualLanDeleted { deleted }))
        }
        DesiredStateCommand::CreateVirtualLanPeer { peer } => Some(apply_create_peer(state, peer)),
        DesiredStateCommand::PatchVirtualLanPeer {
            vlan_id,
            peer_id,
            name,
            virtual_ipv4,
            virtual_ipv6,
            exported_subnets,
        } => Some(apply_patch_peer(
            state,
            vlan_id,
            peer_id,
            name.as_deref(),
            virtual_ipv4.as_ref().map(Option::as_deref),
            virtual_ipv6.as_ref().map(Option::as_deref),
            exported_subnets.as_deref(),
        )),
        DesiredStateCommand::DeleteVirtualLanPeer { vlan_id, peer_id } => {
            let matches = state
                .virtual_lan_peers
                .get(peer_id)
                .is_some_and(|p| p.vlan_id == *vlan_id);
            let deleted = if matches {
                state.virtual_lan_peers.remove(peer_id).is_some()
            } else {
                false
            };
            Some(Ok(DesiredStateApplyResult::VirtualLanPeerDeleted {
                deleted,
            }))
        }
        DesiredStateCommand::RevokeVirtualLanPeerKey {
            user_id,
            public_key,
        } => Some(apply_revoke_key(state, user_id, public_key)),
        _ => None,
    }
}

fn invalid(reason: impl Into<String>) -> StoreError {
    DomainError::InvalidVirtualLan {
        reason: reason.into(),
    }
    .into()
}

fn normalize_name(raw: &str, field: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid(format!("{field} must not be empty")));
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(invalid(format!(
            "{field} exceeds {MAX_DISPLAY_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_vlan_cidrs(
    v4_raw: Option<&str>,
    v6_raw: Option<&str>,
) -> Result<(Option<Ipv4Net>, Option<Ipv6Net>), StoreError> {
    let v4 = v4_raw
        .map(parse_virtual_ipv4_cidr)
        .transpose()
        .map_err(invalid)?;
    let v6 = v6_raw
        .map(parse_virtual_ipv6_cidr)
        .transpose()
        .map_err(invalid)?;
    if v4.is_none() && v6.is_none() {
        return Err(invalid(
            "at least one of virtual_ipv4_cidr or virtual_ipv6_cidr is required",
        ));
    }
    Ok((v4, v6))
}

fn ensure_pool_disjoint_from_other_vlans(
    state: &PersistedState,
    exclude_vlan_id: Option<&str>,
    v4: Option<Ipv4Net>,
    v6: Option<Ipv6Net>,
) -> Result<(), StoreError> {
    for other in state.virtual_lans.values() {
        if exclude_vlan_id == Some(other.vlan_id.as_str()) {
            continue;
        }
        if let (Some(new_v4), Some(other_raw)) = (v4, other.virtual_ipv4_cidr.as_deref())
            && let Ok(other_v4) = other_raw.parse::<Ipv4Net>()
            && ipv4_nets_overlap(new_v4, other_v4)
        {
            return Err(DomainError::VirtualCidrOverlap {
                reason: format!(
                    "virtual_ipv4_cidr {new_v4} overlaps vlan {} ({other_v4})",
                    other.vlan_id
                ),
            }
            .into());
        }
        if let (Some(new_v6), Some(other_raw)) = (v6, other.virtual_ipv6_cidr.as_deref())
            && let Ok(other_v6) = other_raw.parse::<Ipv6Net>()
            && ipv6_nets_overlap(new_v6, other_v6)
        {
            return Err(DomainError::VirtualCidrOverlap {
                reason: format!(
                    "virtual_ipv6_cidr {new_v6} overlaps vlan {} ({other_v6})",
                    other.vlan_id
                ),
            }
            .into());
        }
    }
    Ok(())
}

fn ensure_hub_capacity(
    state: &PersistedState,
    hub_node_id: &str,
    exclude_vlan_id: Option<&str>,
) -> Result<(), StoreError> {
    let count = state
        .virtual_lans
        .values()
        .filter(|v| v.hub_node_id == hub_node_id && exclude_vlan_id != Some(v.vlan_id.as_str()))
        .count();
    if count >= MAX_VIRTUAL_LANS_PER_HUB {
        return Err(DomainError::VirtualLanCapacityExceeded {
            reason: format!(
                "hub node {hub_node_id} already serves {MAX_VIRTUAL_LANS_PER_HUB} virtual lans"
            ),
        }
        .into());
    }
    Ok(())
}

fn apply_create_vlan(
    state: &mut PersistedState,
    vlan: &VirtualLan,
) -> Result<DesiredStateApplyResult, StoreError> {
    validate_vlan_id(&vlan.vlan_id).map_err(invalid)?;
    let name = normalize_name(&vlan.name, "name")?;
    validate_payload_mtu(vlan.payload_mtu).map_err(invalid)?;
    if state.virtual_lans.contains_key(&vlan.vlan_id) {
        return Err(DomainError::VirtualLanExists {
            vlan_id: vlan.vlan_id.clone(),
        }
        .into());
    }
    if !state.nodes.contains_key(&vlan.hub_node_id) {
        return Err(DomainError::MissingNode {
            node_id: vlan.hub_node_id.clone(),
        }
        .into());
    }
    membership_operation::ensure_virtual_lan_hub_mutation_is_allowed(state, &vlan.hub_node_id)?;
    ensure_hub_capacity(state, &vlan.hub_node_id, None)?;
    let (v4, v6) = parse_vlan_cidrs(
        vlan.virtual_ipv4_cidr.as_deref(),
        vlan.virtual_ipv6_cidr.as_deref(),
    )?;
    ensure_pool_disjoint_from_other_vlans(state, None, v4, v6)?;
    let saved = VirtualLan {
        vlan_id: vlan.vlan_id.clone(),
        name,
        virtual_ipv4_cidr: v4.map(|n| n.to_string()),
        virtual_ipv6_cidr: v6.map(|n| n.to_string()),
        hub_node_id: vlan.hub_node_id.clone(),
        payload_mtu: vlan.payload_mtu,
    };
    state
        .virtual_lans
        .insert(saved.vlan_id.clone(), saved.clone());
    Ok(DesiredStateApplyResult::VirtualLanUpserted { vlan: saved })
}

fn ensure_new_pool_disjoint_from_peers_exports(
    state: &PersistedState,
    vlan_id: &str,
    new_v4: Option<Ipv4Net>,
    new_v6: Option<Ipv6Net>,
) -> Result<(), StoreError> {
    for peer in state
        .virtual_lan_peers
        .values()
        .filter(|p| p.vlan_id == vlan_id)
    {
        for subnet in &peer.exported_subnets {
            let Ok(exported) = subnet.cidr.parse::<IpNet>() else {
                continue;
            };
            if let Some(pool) = new_v4
                && ip_nets_overlap(IpNet::V4(pool), exported)
            {
                return Err(DomainError::VirtualCidrOverlap {
                    reason: format!(
                        "virtual_ipv4_cidr {pool} overlaps peer {} export {exported}",
                        peer.peer_id
                    ),
                }
                .into());
            }
            if let Some(pool) = new_v6
                && ip_nets_overlap(IpNet::V6(pool), exported)
            {
                return Err(DomainError::VirtualCidrOverlap {
                    reason: format!(
                        "virtual_ipv6_cidr {pool} overlaps peer {} export {exported}",
                        peer.peer_id
                    ),
                }
                .into());
            }
        }
    }
    Ok(())
}

fn apply_patch_vlan(
    state: &mut PersistedState,
    vlan_id: &str,
    name: Option<&str>,
    payload_mtu: Option<u16>,
    hub_node_id: Option<&str>,
    new_v4_raw: Option<&str>,
    new_v6_raw: Option<&str>,
) -> Result<DesiredStateApplyResult, StoreError> {
    let mut next_vlan = state.virtual_lans.get(vlan_id).cloned().ok_or_else(|| {
        DomainError::VirtualLanNotFound {
            vlan_id: vlan_id.to_string(),
        }
    })?;
    if let Some(raw_name) = name {
        next_vlan.name = normalize_name(raw_name, "name")?;
    }
    if let Some(mtu) = payload_mtu {
        validate_payload_mtu(mtu).map_err(invalid)?;
        next_vlan.payload_mtu = mtu;
    }
    if let Some(new_hub) = hub_node_id
        && new_hub != next_vlan.hub_node_id
    {
        if !state.nodes.contains_key(new_hub) {
            return Err(DomainError::MissingNode {
                node_id: new_hub.to_string(),
            }
            .into());
        }
        membership_operation::ensure_virtual_lan_hub_mutation_is_allowed(state, new_hub)?;
        ensure_hub_capacity(state, new_hub, Some(vlan_id))?;
        next_vlan.hub_node_id = new_hub.to_string();
    }
    let added_v4 = if let Some(raw) = new_v4_raw {
        if next_vlan.virtual_ipv4_cidr.is_some() {
            return Err(invalid(
                "cannot modify or shrink an already enabled virtual_ipv4_cidr",
            ));
        }
        Some(parse_virtual_ipv4_cidr(raw).map_err(invalid)?)
    } else {
        None
    };
    let added_v6 = if let Some(raw) = new_v6_raw {
        if next_vlan.virtual_ipv6_cidr.is_some() {
            return Err(invalid(
                "cannot modify or shrink an already enabled virtual_ipv6_cidr",
            ));
        }
        Some(parse_virtual_ipv6_cidr(raw).map_err(invalid)?)
    } else {
        None
    };
    ensure_pool_disjoint_from_other_vlans(state, Some(vlan_id), added_v4, added_v6)?;
    ensure_new_pool_disjoint_from_peers_exports(state, vlan_id, added_v4, added_v6)?;

    // Backfill newly enabled address families deterministically in peer_id asc order.
    let mut peer_ids: Vec<String> = state
        .virtual_lan_peers
        .values()
        .filter(|p| p.vlan_id == vlan_id)
        .map(|p| p.peer_id.clone())
        .collect();
    peer_ids.sort();

    let mut backfilled_v4 = Vec::<(String, Ipv4Addr)>::new();
    if let Some(pool) = added_v4 {
        let mut used = BTreeSet::new();
        for peer_id in &peer_ids {
            let ip = allocate_lowest_ipv4(pool, &used).ok_or_else(|| {
                DomainError::VirtualLanCapacityExceeded {
                    reason: format!("virtual_ipv4_cidr {pool} exhausted while backfilling peers"),
                }
            })?;
            used.insert(ip);
            backfilled_v4.push((peer_id.clone(), ip));
        }
        next_vlan.virtual_ipv4_cidr = Some(pool.to_string());
    }
    let mut backfilled_v6 = Vec::<(String, Ipv6Addr)>::new();
    if let Some(pool) = added_v6 {
        let mut used = BTreeSet::new();
        for peer_id in &peer_ids {
            let ip = allocate_lowest_ipv6(pool, &used).ok_or_else(|| {
                DomainError::VirtualLanCapacityExceeded {
                    reason: format!("virtual_ipv6_cidr {pool} exhausted while backfilling peers"),
                }
            })?;
            used.insert(ip);
            backfilled_v6.push((peer_id.clone(), ip));
        }
        next_vlan.virtual_ipv6_cidr = Some(pool.to_string());
    }

    for (peer_id, ip) in backfilled_v4 {
        if let Some(peer) = state.virtual_lan_peers.get_mut(&peer_id) {
            peer.virtual_ipv4 = Some(ip.to_string());
        }
    }
    for (peer_id, ip) in backfilled_v6 {
        if let Some(peer) = state.virtual_lan_peers.get_mut(&peer_id) {
            peer.virtual_ipv6 = Some(ip.to_string());
        }
    }
    state
        .virtual_lans
        .insert(next_vlan.vlan_id.clone(), next_vlan.clone());
    let peers_missing_hub_membership = peer_ids
        .into_iter()
        .filter(|peer_id| {
            state.virtual_lan_peers.get(peer_id).is_some_and(|peer| {
                !user_has_compatible_hub_membership(state, &peer.user_id, &next_vlan.hub_node_id)
            })
        })
        .collect();
    Ok(DesiredStateApplyResult::VirtualLanPatched {
        vlan: next_vlan,
        peers_missing_hub_membership,
    })
}

fn validate_exported_subnets(
    state: &PersistedState,
    vlan: &VirtualLan,
    exclude_peer_id: Option<&str>,
    raw_subnets: &[ExportedSubnet],
) -> Result<Vec<ExportedSubnet>, StoreError> {
    if raw_subnets.len() > MAX_EXPORTED_SUBNETS_PER_PEER {
        return Err(DomainError::VirtualLanCapacityExceeded {
            reason: format!("peer cannot export more than {MAX_EXPORTED_SUBNETS_PER_PEER} subnets"),
        }
        .into());
    }
    let pool_v4 = vlan
        .virtual_ipv4_cidr
        .as_deref()
        .and_then(|s| s.parse::<Ipv4Net>().ok());
    let pool_v6 = vlan
        .virtual_ipv6_cidr
        .as_deref()
        .and_then(|s| s.parse::<Ipv6Net>().ok());
    let mut parsed_self = Vec::<IpNet>::with_capacity(raw_subnets.len());
    let mut normalized = Vec::<ExportedSubnet>::with_capacity(raw_subnets.len());
    for subnet in raw_subnets {
        let net = parse_exported_subnet_cidr(&subnet.cidr).map_err(invalid)?;
        match net {
            IpNet::V4(_) if pool_v4.is_none() => {
                return Err(DomainError::SubnetFamilyMismatch {
                    reason: format!(
                        "IPv4 export {net} requires virtual_ipv4_cidr on vlan {}",
                        vlan.vlan_id
                    ),
                }
                .into());
            }
            IpNet::V6(_) if pool_v6.is_none() => {
                return Err(DomainError::SubnetFamilyMismatch {
                    reason: format!(
                        "IPv6 export {net} requires virtual_ipv6_cidr on vlan {}",
                        vlan.vlan_id
                    ),
                }
                .into());
            }
            _ => {}
        }
        if let Some(pool) = pool_v4
            && ip_nets_overlap(IpNet::V4(pool), net)
        {
            return Err(DomainError::VirtualCidrOverlap {
                reason: format!("exported subnet {net} overlaps virtual_ipv4_cidr {pool}"),
            }
            .into());
        }
        if let Some(pool) = pool_v6
            && ip_nets_overlap(IpNet::V6(pool), net)
        {
            return Err(DomainError::VirtualCidrOverlap {
                reason: format!("exported subnet {net} overlaps virtual_ipv6_cidr {pool}"),
            }
            .into());
        }
        for prev in &parsed_self {
            if ip_nets_overlap(*prev, net) {
                return Err(DomainError::VirtualCidrOverlap {
                    reason: format!("exported subnets {prev} and {net} overlap on the same peer"),
                }
                .into());
            }
        }
        for other in state
            .virtual_lan_peers
            .values()
            .filter(|p| p.vlan_id == vlan.vlan_id && exclude_peer_id != Some(p.peer_id.as_str()))
        {
            for other_subnet in &other.exported_subnets {
                let Ok(other_net) = other_subnet.cidr.parse::<IpNet>() else {
                    continue;
                };
                if ip_nets_overlap(other_net, net) {
                    return Err(DomainError::VirtualCidrOverlap {
                        reason: format!(
                            "exported subnet {net} overlaps peer {} ({other_net}) in vlan {}",
                            other.peer_id, vlan.vlan_id
                        ),
                    }
                    .into());
                }
            }
        }
        let label = match subnet.label.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(text) if text.chars().count() > MAX_DISPLAY_NAME_CHARS => {
                return Err(invalid(format!(
                    "exported subnet label exceeds {MAX_DISPLAY_NAME_CHARS} characters"
                )));
            }
            Some(text) => Some(text.to_string()),
        };
        parsed_self.push(net);
        normalized.push(ExportedSubnet {
            cidr: net.to_string(),
            label,
            snat_mode: subnet.snat_mode,
        });
    }
    Ok(normalized)
}

fn used_peer_ips(
    state: &PersistedState,
    vlan_id: &str,
    exclude_peer_id: Option<&str>,
) -> (BTreeSet<Ipv4Addr>, BTreeSet<Ipv6Addr>) {
    let mut used_v4 = BTreeSet::new();
    let mut used_v6 = BTreeSet::new();
    for peer in state
        .virtual_lan_peers
        .values()
        .filter(|p| p.vlan_id == vlan_id && exclude_peer_id != Some(p.peer_id.as_str()))
    {
        if let Some(ip) = peer
            .virtual_ipv4
            .as_deref()
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
        {
            used_v4.insert(ip);
        }
        if let Some(ip) = peer
            .virtual_ipv6
            .as_deref()
            .and_then(|s| s.parse::<Ipv6Addr>().ok())
        {
            used_v6.insert(ip);
        }
    }
    (used_v4, used_v6)
}

fn resolve_peer_ipv4(
    vlan: &VirtualLan,
    requested: Option<&str>,
    used: &BTreeSet<Ipv4Addr>,
) -> Result<Option<String>, StoreError> {
    let Some(pool_raw) = vlan.virtual_ipv4_cidr.as_deref() else {
        if requested.is_some() {
            return Err(invalid(format!(
                "vlan {} does not enable virtual_ipv4_cidr",
                vlan.vlan_id
            )));
        }
        return Ok(None);
    };
    let pool: Ipv4Net = pool_raw
        .parse()
        .map_err(|_| invalid("bad vlan ipv4 pool"))?;
    let ip = match requested {
        Some(raw) => {
            let parsed: Ipv4Addr = raw
                .trim()
                .parse()
                .map_err(|_| invalid(format!("invalid virtual_ipv4: {raw}")))?;
            if !is_usable_ipv4_host(pool, parsed) {
                return Err(invalid(format!(
                    "virtual_ipv4 {parsed} is outside usable host range of {pool}"
                )));
            }
            if used.contains(&parsed) {
                return Err(DomainError::VirtualCidrOverlap {
                    reason: format!("virtual_ipv4 {parsed} is already assigned"),
                }
                .into());
            }
            parsed
        }
        None => allocate_lowest_ipv4(pool, used).ok_or_else(|| {
            DomainError::VirtualLanCapacityExceeded {
                reason: format!("virtual_ipv4_cidr {pool} has no free host address"),
            }
        })?,
    };
    Ok(Some(ip.to_string()))
}

fn resolve_peer_ipv6(
    vlan: &VirtualLan,
    requested: Option<&str>,
    used: &BTreeSet<Ipv6Addr>,
) -> Result<Option<String>, StoreError> {
    let Some(pool_raw) = vlan.virtual_ipv6_cidr.as_deref() else {
        if requested.is_some() {
            return Err(invalid(format!(
                "vlan {} does not enable virtual_ipv6_cidr",
                vlan.vlan_id
            )));
        }
        return Ok(None);
    };
    let pool: Ipv6Net = pool_raw
        .parse()
        .map_err(|_| invalid("bad vlan ipv6 pool"))?;
    let ip = match requested {
        Some(raw) => {
            let parsed: Ipv6Addr = raw
                .trim()
                .parse()
                .map_err(|_| invalid(format!("invalid virtual_ipv6: {raw}")))?;
            if !is_usable_ipv6_host(pool, parsed) {
                return Err(invalid(format!(
                    "virtual_ipv6 {parsed} is outside usable host range of {pool}"
                )));
            }
            if used.contains(&parsed) {
                return Err(DomainError::VirtualCidrOverlap {
                    reason: format!("virtual_ipv6 {parsed} is already assigned"),
                }
                .into());
            }
            parsed
        }
        None => allocate_lowest_ipv6(pool, used).ok_or_else(|| {
            DomainError::VirtualLanCapacityExceeded {
                reason: format!("virtual_ipv6_cidr {pool} has no free host address"),
            }
        })?,
    };
    Ok(Some(ip.to_string()))
}

fn apply_create_peer(
    state: &mut PersistedState,
    peer: &VirtualLanPeer,
) -> Result<DesiredStateApplyResult, StoreError> {
    let vlan = state
        .virtual_lans
        .get(&peer.vlan_id)
        .cloned()
        .ok_or_else(|| DomainError::VirtualLanNotFound {
            vlan_id: peer.vlan_id.clone(),
        })?;
    if !state.users.contains_key(&peer.user_id) {
        return Err(DomainError::MissingUser {
            user_id: peer.user_id.clone(),
        }
        .into());
    }
    if peer.peer_id.trim().is_empty() {
        return Err(invalid("peer_id must not be empty"));
    }
    if state.virtual_lan_peers.contains_key(&peer.peer_id) {
        return Err(invalid(format!("peer_id already exists: {}", peer.peer_id)));
    }
    validate_peer_public_key(&peer.public_key).map_err(invalid)?;
    let name = normalize_name(&peer.name, "name")?;
    if !user_has_compatible_hub_membership(state, &peer.user_id, &vlan.hub_node_id) {
        return Err(DomainError::UserMissingHubMembership {
            user_id: peer.user_id.clone(),
            node_id: vlan.hub_node_id.clone(),
        }
        .into());
    }
    for existing in state.virtual_lan_peers.values() {
        if existing.public_key == peer.public_key {
            if existing.user_id != peer.user_id {
                return Err(DomainError::PeerKeyOwnedByOtherUser {
                    public_key: peer.public_key.clone(),
                    owner_user_id: existing.user_id.clone(),
                }
                .into());
            }
            if existing.vlan_id == peer.vlan_id {
                return Err(DomainError::PeerAlreadyInVirtualLan {
                    vlan_id: peer.vlan_id.clone(),
                    public_key: peer.public_key.clone(),
                }
                .into());
            }
        }
    }
    let peer_count = state
        .virtual_lan_peers
        .values()
        .filter(|p| p.vlan_id == vlan.vlan_id)
        .count();
    if peer_count >= MAX_PEERS_PER_VIRTUAL_LAN {
        return Err(DomainError::VirtualLanCapacityExceeded {
            reason: format!(
                "vlan {} already has {MAX_PEERS_PER_VIRTUAL_LAN} peers",
                vlan.vlan_id
            ),
        }
        .into());
    }
    let (used_v4, used_v6) = used_peer_ips(state, &vlan.vlan_id, None);
    let virtual_ipv4 = resolve_peer_ipv4(&vlan, peer.virtual_ipv4.as_deref(), &used_v4)?;
    let virtual_ipv6 = resolve_peer_ipv6(&vlan, peer.virtual_ipv6.as_deref(), &used_v6)?;
    let exported_subnets = validate_exported_subnets(state, &vlan, None, &peer.exported_subnets)?;
    let saved = VirtualLanPeer {
        peer_id: peer.peer_id.clone(),
        vlan_id: vlan.vlan_id,
        user_id: peer.user_id.clone(),
        public_key: peer.public_key.clone(),
        name,
        virtual_ipv4,
        virtual_ipv6,
        exported_subnets,
    };
    state
        .virtual_lan_peers
        .insert(saved.peer_id.clone(), saved.clone());
    Ok(DesiredStateApplyResult::VirtualLanPeerUpserted { peer: saved })
}

fn apply_patch_peer(
    state: &mut PersistedState,
    vlan_id: &str,
    peer_id: &str,
    name: Option<&str>,
    virtual_ipv4: Option<Option<&str>>,
    virtual_ipv6: Option<Option<&str>>,
    exported_subnets: Option<&[ExportedSubnet]>,
) -> Result<DesiredStateApplyResult, StoreError> {
    let vlan = state.virtual_lans.get(vlan_id).cloned().ok_or_else(|| {
        DomainError::VirtualLanNotFound {
            vlan_id: vlan_id.to_string(),
        }
    })?;
    let mut next = state
        .virtual_lan_peers
        .get(peer_id)
        .filter(|p| p.vlan_id == vlan_id)
        .cloned()
        .ok_or_else(|| DomainError::VirtualLanPeerNotFound {
            vlan_id: vlan_id.to_string(),
            peer_id: peer_id.to_string(),
        })?;
    if let Some(raw_name) = name {
        next.name = normalize_name(raw_name, "name")?;
    }
    let (used_v4, used_v6) = used_peer_ips(state, vlan_id, Some(peer_id));
    if let Some(req_v4) = virtual_ipv4 {
        next.virtual_ipv4 = resolve_peer_ipv4(&vlan, req_v4, &used_v4)?;
    }
    if let Some(req_v6) = virtual_ipv6 {
        next.virtual_ipv6 = resolve_peer_ipv6(&vlan, req_v6, &used_v6)?;
    }
    if let Some(subnets) = exported_subnets {
        next.exported_subnets = validate_exported_subnets(state, &vlan, Some(peer_id), subnets)?;
    }
    state
        .virtual_lan_peers
        .insert(next.peer_id.clone(), next.clone());
    Ok(DesiredStateApplyResult::VirtualLanPeerUpserted { peer: next })
}

fn apply_revoke_key(
    state: &mut PersistedState,
    user_id: &str,
    public_key: &str,
) -> Result<DesiredStateApplyResult, StoreError> {
    if !state.users.contains_key(user_id) {
        return Err(DomainError::MissingUser {
            user_id: user_id.to_string(),
        }
        .into());
    }
    validate_peer_public_key(public_key).map_err(invalid)?;
    let mut revoked_peer_ids: Vec<String> = state
        .virtual_lan_peers
        .values()
        .filter(|p| p.user_id == user_id && p.public_key == public_key)
        .map(|p| p.peer_id.clone())
        .collect();
    revoked_peer_ids.sort();
    for peer_id in &revoked_peer_ids {
        state.virtual_lan_peers.remove(peer_id);
    }
    Ok(DesiredStateApplyResult::VirtualLanPeerKeyRevoked { revoked_peer_ids })
}
