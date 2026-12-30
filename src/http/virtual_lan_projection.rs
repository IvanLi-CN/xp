//! Virtual LAN section rendered for `GET /api/sub/{token}/xp-client` when a valid peer key
//! header is present (ADR 0060).

use std::collections::HashMap;

use serde::Serialize;

use crate::{
    domain::{Endpoint, ExportedSubnetSnatMode, Node, VirtualLan, VirtualLanPeer},
    state::{NodeUserEndpointMembership, virtual_lan::endpoint_is_vlan_hub_compatible},
};

#[derive(Debug, Serialize)]
pub(super) struct ClientProjectionVirtualLan {
    cluster_id: String,
    user_id: String,
    vlan_id: String,
    name: String,
    virtual_ipv4_cidr: Option<String>,
    virtual_ipv6_cidr: Option<String>,
    peer_id: String,
    virtual_ipv4: Option<String>,
    virtual_ipv6: Option<String>,
    hub_node_id: String,
    hub_endpoint_ids: Vec<String>,
    exported_subnets: Vec<ClientProjectionExportedSubnet>,
    remote_subnets: Vec<ClientProjectionRemoteSubnet>,
    payload_mtu: u16,
}

#[derive(Debug, Serialize)]
struct ClientProjectionExportedSubnet {
    cidr: String,
    snat_mode: ExportedSubnetSnatMode,
}

#[derive(Debug, Serialize)]
struct ClientProjectionRemoteSubnet {
    cidr: String,
    label: String,
    peer_id: String,
}

pub(super) struct VirtualLanProjectionInput<'a> {
    pub(super) cluster_id: &'a str,
    pub(super) user_id: &'a str,
    pub(super) peer_public_key: &'a str,
    pub(super) memberships: &'a [NodeUserEndpointMembership],
    pub(super) endpoints: &'a [Endpoint],
    pub(super) nodes: &'a [Node],
    pub(super) virtual_lans: &'a [VirtualLan],
    pub(super) virtual_lan_peers: &'a [VirtualLanPeer],
}

pub(super) fn build_virtual_lans(
    input: VirtualLanProjectionInput<'_>,
) -> Vec<ClientProjectionVirtualLan> {
    let VirtualLanProjectionInput {
        cluster_id,
        user_id,
        peer_public_key,
        memberships,
        endpoints,
        nodes,
        virtual_lans,
        virtual_lan_peers,
    } = input;
    let vlans_by_id: HashMap<&str, &VirtualLan> = virtual_lans
        .iter()
        .map(|vlan| (vlan.vlan_id.as_str(), vlan))
        .collect();
    let endpoints_by_id: HashMap<&str, &Endpoint> = endpoints
        .iter()
        .map(|ep| (ep.endpoint_id.as_str(), ep))
        .collect();
    let nodes_by_id: HashMap<&str, &Node> = nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();

    let mut out = Vec::new();
    for peer in virtual_lan_peers {
        if peer.user_id != user_id || peer.public_key != peer_public_key {
            continue;
        }
        let Some(vlan) = vlans_by_id.get(peer.vlan_id.as_str()).copied() else {
            continue;
        };
        let hub_endpoint_ids = sorted_hub_endpoint_ids(
            &vlan.hub_node_id,
            memberships,
            &endpoints_by_id,
            &nodes_by_id,
        );
        let exported_subnets = peer
            .exported_subnets
            .iter()
            .map(|subnet| ClientProjectionExportedSubnet {
                cidr: subnet.cidr.clone(),
                snat_mode: subnet.snat_mode,
            })
            .collect();
        let mut remote_subnets = Vec::new();
        for other in virtual_lan_peers {
            if other.vlan_id != vlan.vlan_id || other.peer_id == peer.peer_id {
                continue;
            }
            for subnet in &other.exported_subnets {
                let label = subnet
                    .label
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&other.name)
                    .to_string();
                remote_subnets.push(ClientProjectionRemoteSubnet {
                    cidr: subnet.cidr.clone(),
                    label,
                    peer_id: other.peer_id.clone(),
                });
            }
        }
        remote_subnets.sort_by(|a, b| (&a.cidr, &a.peer_id).cmp(&(&b.cidr, &b.peer_id)));
        out.push(ClientProjectionVirtualLan {
            cluster_id: cluster_id.to_string(),
            user_id: user_id.to_string(),
            vlan_id: vlan.vlan_id.clone(),
            name: vlan.name.clone(),
            virtual_ipv4_cidr: vlan.virtual_ipv4_cidr.clone(),
            virtual_ipv6_cidr: vlan.virtual_ipv6_cidr.clone(),
            peer_id: peer.peer_id.clone(),
            virtual_ipv4: peer.virtual_ipv4.clone(),
            virtual_ipv6: peer.virtual_ipv6.clone(),
            hub_node_id: vlan.hub_node_id.clone(),
            hub_endpoint_ids,
            exported_subnets,
            remote_subnets,
            payload_mtu: vlan.payload_mtu,
        });
    }
    out.sort_by(|a, b| (&a.vlan_id, &a.peer_id).cmp(&(&b.vlan_id, &b.peer_id)));
    out
}

fn sorted_hub_endpoint_ids(
    hub_node_id: &str,
    memberships: &[NodeUserEndpointMembership],
    endpoints_by_id: &HashMap<&str, &Endpoint>,
    nodes_by_id: &HashMap<&str, &Node>,
) -> Vec<String> {
    let Some(node) = nodes_by_id.get(hub_node_id).copied() else {
        return Vec::new();
    };
    let mut candidates: Vec<(u8, String)> = memberships
        .iter()
        .filter(|m| m.node_id == hub_node_id)
        .filter_map(|m| {
            let endpoint = endpoints_by_id.get(m.endpoint_id.as_str()).copied()?;
            let priority = endpoint_is_vlan_hub_compatible(endpoint, node)?;
            Some((priority, endpoint.endpoint_id.clone()))
        })
        .collect();
    candidates.sort();
    candidates.dedup();
    candidates.into_iter().map(|(_, id)| id).collect()
}
