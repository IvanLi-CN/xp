//! Credential-free Virtual LAN view models and cross-VLAN conflict checks.

use crate::config::{ClientConfig, ProjectedVirtualLan};
use crate::vlan::{VlanRuntimeStatus, VlanStatusKind};
use ipnet::IpNet;
use std::collections::BTreeMap;

/// View model for one mountable CIDR row inside a Virtual LAN card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualLanSubnetView {
    pub cidr: String,
    pub label: String,
    pub is_virtual: bool,
    pub peer_id: Option<String>,
    pub mounted: bool,
}

/// View model for one projected Virtual LAN card shown in desktop and mobile shells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualLanView {
    pub vlan_id: String,
    pub name: String,
    pub enabled: bool,
    pub status_kind: VlanStatusKind,
    pub status_label: String,
    pub status_tone: String,
    pub status_detail: String,
    pub virtual_ips_text: String,
    pub hub_meta: String,
    pub subnets: Vec<VirtualLanSubnetView>,
}

/// Conflicting mounted CIDR owned by another enabled Virtual LAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlanSubnetConflictItem {
    pub vlan_id: String,
    pub vlan_name: String,
    pub cidr: String,
}

/// Confirmation payload describing a cross-VLAN prefix overlap swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlanSubnetConflict {
    pub target_vlan_id: String,
    pub target_vlan_name: String,
    pub target_cidr: String,
    pub conflicts: Vec<VlanSubnetConflictItem>,
}

impl VlanSubnetConflict {
    /// Human-readable Chinese confirmation summary shown in the Slint banner.
    pub fn message(&self) -> String {
        let existing: Vec<String> = self
            .conflicts
            .iter()
            .map(|c| format!("[{}] {}", c.vlan_name, c.cidr))
            .collect();
        format!(
            "网段 {} 与已挂载的 {} 重叠，是否切换挂载到 [{}]？",
            self.target_cidr,
            existing.join("、"),
            self.target_vlan_name
        )
    }

    /// Returns `(vlan_id, cidr)` pairs that must be unmounted during atomic swap.
    pub fn unmount_pairs(&self) -> Vec<(String, String)> {
        self.conflicts
            .iter()
            .map(|c| (c.vlan_id.clone(), c.cidr.clone()))
            .collect()
    }
}

/// Builds credential-free UI views for all projected Virtual LANs.
pub fn build_virtual_lan_views(
    config: &ClientConfig,
    statuses: &[VlanRuntimeStatus],
) -> Vec<VirtualLanView> {
    let Some(vlans) = config
        .projection
        .as_ref()
        .and_then(|proj| proj.virtual_lans.as_deref())
    else {
        return Vec::new();
    };
    let status_map: BTreeMap<&str, &VlanRuntimeStatus> = statuses
        .iter()
        .map(|st| (st.vlan_id.as_str(), st))
        .collect();
    vlans
        .iter()
        .map(|vlan| {
            build_one_vlan_view(config, vlan, status_map.get(vlan.vlan_id.as_str()).copied())
        })
        .collect()
}

fn build_one_vlan_view(
    config: &ClientConfig,
    vlan: &ProjectedVirtualLan,
    live: Option<&VlanRuntimeStatus>,
) -> VirtualLanView {
    let enabled = config.vlan_is_enabled(&vlan.vlan_id);
    let has_hub = !vlan.dialable_hub_endpoints(&config.endpoints).is_empty();
    let status_kind = if !enabled {
        VlanStatusKind::Disabled
    } else if !has_hub {
        VlanStatusKind::MissingHubMembership
    } else {
        live.map(|s| s.status)
            .unwrap_or(VlanStatusKind::Disconnected)
    };
    let (status_label, status_tone, default_detail) = status_presentation(status_kind);
    let status_detail = live
        .and_then(|s| s.last_error.as_deref())
        .filter(|msg| !msg.is_empty() && !default_detail.is_empty())
        .map(|err| format!("{default_detail}（{err}）"))
        .or_else(|| {
            (!default_detail.is_empty())
                .then(|| default_detail.to_owned())
                .or_else(|| live.and_then(|s| s.last_error.clone()))
        })
        .unwrap_or_default();

    let mut ips = Vec::new();
    if let Some(v4) = vlan.virtual_ipv4.as_deref() {
        ips.push(v4);
    }
    if let Some(v6) = vlan.virtual_ipv6.as_deref() {
        ips.push(v6);
    }
    let virtual_ips_text = if ips.is_empty() {
        "未分配虚拟 IP".to_owned()
    } else {
        ips.join(" · ")
    };

    let mut subnets = Vec::new();
    if let Some(cidr) = vlan.virtual_ipv4_cidr.as_deref() {
        subnets.push(VirtualLanSubnetView {
            cidr: cidr.to_owned(),
            label: "虚拟设备网段 (IPv4)".to_owned(),
            is_virtual: true,
            peer_id: None,
            mounted: config.vlan_virtual_cidr_mounted(&vlan.vlan_id, cidr),
        });
    }
    if let Some(cidr) = vlan.virtual_ipv6_cidr.as_deref() {
        subnets.push(VirtualLanSubnetView {
            cidr: cidr.to_owned(),
            label: "虚拟设备网段 (IPv6)".to_owned(),
            is_virtual: true,
            peer_id: None,
            mounted: config.vlan_virtual_cidr_mounted(&vlan.vlan_id, cidr),
        });
    }
    for remote in &vlan.remote_subnets {
        let label = remote
            .label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("节点 {} 导出", remote.peer_id));
        subnets.push(VirtualLanSubnetView {
            cidr: remote.cidr.clone(),
            label,
            is_virtual: false,
            peer_id: Some(remote.peer_id.clone()),
            mounted: config.vlan_subnet_mounted(&vlan.vlan_id, &remote.cidr),
        });
    }

    VirtualLanView {
        vlan_id: vlan.vlan_id.clone(),
        name: vlan.name.clone(),
        enabled,
        status_kind,
        status_label: status_label.to_owned(),
        status_tone: status_tone.to_owned(),
        status_detail,
        virtual_ips_text,
        hub_meta: format!("Hub: {} · MTU {}", vlan.hub_node_id, vlan.payload_mtu),
        subnets,
    }
}

fn status_presentation(kind: VlanStatusKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        VlanStatusKind::Connected => ("已连接", "ok", ""),
        VlanStatusKind::Connecting => ("连接中", "accent", ""),
        VlanStatusKind::Disconnected => ("未连接", "muted", ""),
        VlanStatusKind::Disabled => ("已关闭", "muted", ""),
        VlanStatusKind::MissingHubMembership => (
            "缺少 Hub 成员",
            "warn",
            "当前账户在 Hub 节点上无可用兼容端点，已挂起并卸载路由",
        ),
        VlanStatusKind::Revoked => (
            "已撤权",
            "danger",
            "该设备或专网准入已被撤销，请刷新订阅同步",
        ),
        VlanStatusKind::BannedBackoff => (
            "受限退避",
            "warn",
            "Hub 拒绝或节点配额受限，已卸载路由并按退避重试",
        ),
        VlanStatusKind::Error => ("异常", "danger", "连接或挂载失败"),
    }
}

/// Computes the concise home/tray summary line and whether any Virtual LAN is connected.
pub fn summarize_virtual_lans(vlans: &[VirtualLanView]) -> (String, bool) {
    if vlans.is_empty() {
        return ("未配置专网".to_owned(), false);
    }
    let connected = vlans
        .iter()
        .filter(|v| v.status_kind == VlanStatusKind::Connected)
        .count();
    let enabled = vlans.iter().filter(|v| v.enabled).count();
    let summary = if connected > 0 {
        format!("{connected} 个已连接 · 共 {} 个专网", vlans.len())
    } else if enabled > 0 {
        format!("{enabled} 个已启用 · 共 {} 个专网", vlans.len())
    } else {
        format!("{} 个可用专网 · 未启用", vlans.len())
    };
    (summary, connected > 0)
}

fn prefixes_overlap(a: IpNet, b: IpNet) -> bool {
    match (a.trunc(), b.trunc()) {
        (IpNet::V4(na), IpNet::V4(nb)) => na.contains(&nb) || nb.contains(&na),
        (IpNet::V6(na), IpNet::V6(nb)) => na.contains(&nb) || nb.contains(&na),
        _ => false,
    }
}

/// Checks whether mounting `(target_vlan_id, target_cidr)` overlaps any mounted CIDR on another
/// enabled Virtual LAN.
pub fn find_cross_vlan_subnet_conflicts(
    config: &ClientConfig,
    target_vlan_id: &str,
    target_cidr: &str,
) -> Option<VlanSubnetConflict> {
    let target_net: IpNet = target_cidr.parse().ok()?;
    let vlans = config
        .projection
        .as_ref()
        .and_then(|proj| proj.virtual_lans.as_deref())?;
    let target_vlan_name = vlans
        .iter()
        .find(|v| v.vlan_id == target_vlan_id)
        .map(|v| v.name.clone())
        .unwrap_or_else(|| target_vlan_id.to_owned());
    let mut conflicts = Vec::new();
    for vlan in vlans {
        if vlan.vlan_id == target_vlan_id || !config.vlan_is_enabled(&vlan.vlan_id) {
            continue;
        }
        let mut candidates: Vec<(&str, bool)> = Vec::new();
        if let Some(c) = vlan.virtual_ipv4_cidr.as_deref() {
            candidates.push((c, config.vlan_virtual_cidr_mounted(&vlan.vlan_id, c)));
        }
        if let Some(c) = vlan.virtual_ipv6_cidr.as_deref() {
            candidates.push((c, config.vlan_virtual_cidr_mounted(&vlan.vlan_id, c)));
        }
        for remote in &vlan.remote_subnets {
            candidates.push((
                remote.cidr.as_str(),
                config.vlan_subnet_mounted(&vlan.vlan_id, &remote.cidr),
            ));
        }
        for (raw, mounted) in candidates {
            if !mounted {
                continue;
            }
            if let Ok(other_net) = raw.parse::<IpNet>()
                && prefixes_overlap(target_net, other_net)
            {
                conflicts.push(VlanSubnetConflictItem {
                    vlan_id: vlan.vlan_id.clone(),
                    vlan_name: vlan.name.clone(),
                    cidr: raw.to_owned(),
                });
            }
        }
    }
    (!conflicts.is_empty()).then_some(VlanSubnetConflict {
        target_vlan_id: target_vlan_id.to_owned(),
        target_vlan_name,
        target_cidr: target_cidr.to_owned(),
        conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        ClientIngressConfig, DnsConfig, Endpoint, LimitsConfig, ProjectedRemoteSubnet,
        ProjectionState, ServerConfig, TransportConfig, TunConfig,
    };
    use crate::routing::RoutingConfig;
    use crate::vlan_config::VlanMountPrefs;

    fn sample_cfg(vlans: Vec<ProjectedVirtualLan>) -> ClientConfig {
        let ep = Endpoint {
            id: "ep-1".into(),
            name: "ep".into(),
            node_id: Some("node-1".into()),
            node_name: None,
            region: None,
            server: ServerConfig {
                dialer_proxy: None,
                address: "198.51.100.1:8443".into(),
                transport: TransportConfig::Hysteria2 {
                    server_name: "edge.example.com".into(),
                    auth: "u:p".into(),
                    cert_pin_sha256: None,
                    obfs_password: None,
                    allow_insecure: false,
                },
            },
        };
        ClientConfig {
            schema_version: 1,
            wan_iface: None,
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 64,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                cache_max_size: 64,
                ..DnsConfig::default()
            },
            sniffer: Default::default(),
            diagnostics: Default::default(),
            server: None,
            endpoints: vec![ep],
            selected: "ep-1".into(),
            subscription: None,
            projection: Some(ProjectionState {
                generation: "g1".into(),
                interval_secs: None,
                preferred_selected: String::new(),
                quota: None,
                virtual_lans: Some(vlans),
            }),
            reality_private_key: None,
            vlan_peer_private_key: None,
            vlan_peer_name: None,
            vlan_mounts: BTreeMap::new(),
            ingress: Some(ClientIngressConfig::default()),
            routing: RoutingConfig::default(),
        }
    }

    fn make_vlan(id: &str, name: &str, remote: &[&str], hub_eps: &[&str]) -> ProjectedVirtualLan {
        ProjectedVirtualLan {
            cluster_id: "c1".into(),
            user_id: "u1".into(),
            vlan_id: id.into(),
            name: name.into(),
            virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
            virtual_ipv6_cidr: None,
            peer_id: "p1".into(),
            virtual_ipv4: Some("100.64.10.2".into()),
            virtual_ipv6: None,
            hub_node_id: "node-1".into(),
            hub_endpoint_ids: hub_eps.iter().map(|s| (*s).to_owned()).collect(),
            exported_subnets: Vec::new(),
            remote_subnets: remote
                .iter()
                .map(|c| ProjectedRemoteSubnet {
                    cidr: (*c).to_owned(),
                    label: Some("家里 LAN".into()),
                    peer_id: "p2".into(),
                })
                .collect(),
            payload_mtu: 1380,
        }
    }

    #[test]
    fn builds_vlan_views_with_degraded_hub_hint_and_summary() {
        let mut cfg = sample_cfg(vec![
            make_vlan("vlan-a", "Home", &["192.168.31.0/24"], &["ep-1"]),
            make_vlan("vlan-b", "Office", &["10.10.0.0/16"], &[]),
        ]);
        cfg.vlan_mounts.insert(
            "vlan-a".into(),
            VlanMountPrefs {
                enabled: true,
                mounted_subnets: [("192.168.31.0/24".into(), true)].into_iter().collect(),
            },
        );
        cfg.vlan_mounts.insert(
            "vlan-b".into(),
            VlanMountPrefs {
                enabled: true,
                mounted_subnets: BTreeMap::new(),
            },
        );
        let statuses = vec![VlanRuntimeStatus {
            vlan_id: "vlan-a".into(),
            status: VlanStatusKind::Connected,
            active_endpoint_id: Some("ep-1".into()),
            assigned_peer_slot_id: Some(2),
            payload_mtu: Some(1380),
            last_error: None,
            tx_packets: 0,
            rx_packets: 0,
            tx_bytes: 0,
            rx_bytes: 0,
            rpf_dropped: 0,
            invalid_dropped: 0,
            mtu_icmp_sent: 0,
        }];
        let views = build_virtual_lan_views(&cfg, &statuses);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].status_label, "已连接");
        assert_eq!(views[0].subnets.len(), 2);
        assert!(views[0].subnets[0].is_virtual && views[0].subnets[0].mounted);
        assert!(!views[0].subnets[1].is_virtual && views[0].subnets[1].mounted);
        assert_eq!(views[1].status_kind, VlanStatusKind::MissingHubMembership);
        assert!(views[1].status_detail.contains("Hub"));

        let (summary, any_conn) = summarize_virtual_lans(&views);
        assert!(any_conn);
        assert!(summary.contains("1 个已连接"));
    }

    #[test]
    fn detects_cross_vlan_equal_subnet_and_supernet_overlaps_ignoring_disabled() {
        let mut cfg = sample_cfg(vec![
            make_vlan("vlan-a", "Home", &["192.168.1.0/24"], &["ep-1"]),
            make_vlan("vlan-b", "Friend", &["192.168.1.128/25"], &["ep-1"]),
            make_vlan("vlan-c", "Disabled", &["192.168.0.0/16"], &["ep-1"]),
        ]);
        cfg.vlan_mounts.insert(
            "vlan-a".into(),
            VlanMountPrefs {
                enabled: true,
                mounted_subnets: [("192.168.1.0/24".into(), true)].into_iter().collect(),
            },
        );
        cfg.vlan_mounts.insert(
            "vlan-b".into(),
            VlanMountPrefs {
                enabled: true,
                mounted_subnets: BTreeMap::new(),
            },
        );
        cfg.vlan_mounts.insert(
            "vlan-c".into(),
            VlanMountPrefs {
                enabled: false,
                mounted_subnets: [("192.168.0.0/16".into(), true)].into_iter().collect(),
            },
        );

        let conflict = find_cross_vlan_subnet_conflicts(&cfg, "vlan-b", "192.168.1.128/25")
            .expect("must detect overlap with vlan-a");
        assert_eq!(conflict.conflicts.len(), 1);
        assert_eq!(conflict.conflicts[0].vlan_id, "vlan-a");
        assert_eq!(
            conflict.unmount_pairs(),
            vec![("vlan-a".to_owned(), "192.168.1.0/24".to_owned())]
        );
        assert!(conflict.message().contains("Home"));
        assert!(find_cross_vlan_subnet_conflicts(&cfg, "vlan-b", "10.200.0.0/16").is_none());
    }
}
