//! Android single-TUN Virtual LAN host coordinator and conflict planner.

use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use xp_client::config::ClientConfig;
use xp_client::packet_io::PacketIo;
use xp_client::session::ClientSession;
use xp_client::vlan::demux::{
    ChannelPacketIo, DEFAULT_TUN_IPV4, DEFAULT_TUN_IPV6, DemuxRoute, IpNet, SingleTunDemux,
};
use xp_client::vlan::tcp_dial::SmoltcpVlanDialer;
use xp_client::vlan::{VlanRuntimeStatus, VlanStatusKind};
use xp_client_ui::platform::{VlanHostOverlay, VlanSubnetHostState};

/// Point-to-point Android `VpnService` IPv4 range (`10.0.0.2/30`).
pub const ANDROID_TUN_CONFLICT_CIDR: &str = "10.0.0.0/30";

/// Computed single-TUN mount plan across all projected Virtual LANs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AndroidVlanPlan {
    pub per_vlan_routes: BTreeMap<String, Vec<IpNet>>,
    pub subnet_states: BTreeMap<(String, String), VlanSubnetHostState>,
    pub priority_cidrs: Vec<IpNet>,
    pub ipv6_routes: Vec<String>,
    pub min_payload_mtu: Option<u16>,
    pub has_enabled_runnable: bool,
}

/// Summary returned after reconciling live Virtual LAN sessions over `SingleTunDemux`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub ipv6_routes: Vec<String>,
    pub min_payload_mtu: Option<u16>,
    pub needs_vpn_reload: bool,
    pub has_enabled_runnable: bool,
}

fn nets_overlap(a: IpNet, b: IpNet) -> bool {
    match (a.trunc(), b.trunc()) {
        (IpNet::V4(na), IpNet::V4(nb)) => na.contains(&nb) || nb.contains(&na),
        (IpNet::V6(na), IpNet::V6(nb)) => na.contains(&nb) || nb.contains(&na),
        _ => false,
    }
}

/// Evaluates local physical/TUN overlap suspension and cross-VLAN conflicts deterministically.
pub fn compute_android_vlan_plan(
    config: &ClientConfig,
    statuses: &[VlanRuntimeStatus],
    physical_subnets: &[IpNet],
) -> AndroidVlanPlan {
    let mut plan = AndroidVlanPlan::default();
    let Some(vlans) = config
        .projection
        .as_ref()
        .and_then(|proj| proj.virtual_lans.as_deref())
    else {
        return plan;
    };

    let mut local_conflicts: Vec<IpNet> = physical_subnets.iter().map(|n| n.trunc()).collect();
    if let Ok(tun_net) = ANDROID_TUN_CONFLICT_CIDR.parse::<IpNet>() {
        local_conflicts.push(tun_net.trunc());
    }

    let status_map: BTreeMap<&str, VlanStatusKind> = statuses
        .iter()
        .map(|s| (s.vlan_id.as_str(), s.status))
        .collect();

    let mut sorted_vlans: Vec<_> = vlans.iter().collect();
    sorted_vlans.sort_by(|a, b| a.vlan_id.cmp(&b.vlan_id));

    let mut claimed: Vec<IpNet> = Vec::new();
    let mut priority_set: BTreeSet<IpNet> = BTreeSet::new();
    let mut ipv6_set: BTreeSet<String> = BTreeSet::new();

    for vlan in sorted_vlans {
        let mut entries: Vec<(String, bool)> = Vec::new();
        if let Some(cidr) = vlan.virtual_ipv4_cidr.as_deref() {
            entries.push((
                cidr.to_owned(),
                config.vlan_virtual_cidr_mounted(&vlan.vlan_id, cidr),
            ));
        }
        if let Some(cidr) = vlan.virtual_ipv6_cidr.as_deref() {
            entries.push((
                cidr.to_owned(),
                config.vlan_virtual_cidr_mounted(&vlan.vlan_id, cidr),
            ));
        }
        for remote in &vlan.remote_subnets {
            entries.push((
                remote.cidr.clone(),
                config.vlan_subnet_mounted(&vlan.vlan_id, &remote.cidr),
            ));
        }

        let enabled = config.vlan_is_enabled(&vlan.vlan_id);
        let has_hub = !vlan.dialable_hub_endpoints(&config.endpoints).is_empty();
        let blocked = matches!(
            status_map.get(vlan.vlan_id.as_str()).copied(),
            Some(
                VlanStatusKind::Revoked
                    | VlanStatusKind::MissingHubMembership
                    | VlanStatusKind::BannedBackoff
            )
        );
        let runnable = enabled && has_hub && !blocked;
        if runnable {
            plan.has_enabled_runnable = true;
        }

        let mut routes_for_vlan: BTreeSet<IpNet> = BTreeSet::new();
        for (raw_cidr, wanted) in entries {
            let key = (vlan.vlan_id.clone(), raw_cidr.clone());
            if !runnable || !wanted {
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::Unmounted);
                continue;
            }
            let Ok(parsed) = raw_cidr.parse::<IpNet>() else {
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::Unmounted);
                continue;
            };
            let net = parsed.trunc();
            if net.prefix_len() == 0 {
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::Unmounted);
                continue;
            }
            if local_conflicts
                .iter()
                .any(|local| nets_overlap(net, *local))
            {
                // Keep suspended CIDR in priority_cidrs so local_proxy sends it direct over Wi-Fi.
                priority_set.insert(net);
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::SuspendedLocalOverlap);
                continue;
            }
            if claimed.iter().any(|other| nets_overlap(net, *other)) {
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::CrossVlanConflict);
                continue;
            }
            routes_for_vlan.insert(net);
            priority_set.insert(net);
            claimed.push(net);
            if matches!(net, IpNet::V6(_)) {
                ipv6_set.insert(net.to_string());
            }
            plan.subnet_states.insert(key, VlanSubnetHostState::Mounted);
        }

        if runnable && !routes_for_vlan.is_empty() {
            plan.min_payload_mtu = Some(match plan.min_payload_mtu {
                Some(cur) => cur.min(vlan.payload_mtu),
                None => vlan.payload_mtu,
            });
            plan.per_vlan_routes
                .insert(vlan.vlan_id.clone(), routes_for_vlan.into_iter().collect());
        }
    }

    plan.priority_cidrs = priority_set.into_iter().collect();
    plan.ipv6_routes = ipv6_set.into_iter().collect();
    plan
}

/// Parses a JSON array of CIDR strings from Kotlin `LinkProperties.linkAddresses`.
pub fn parse_physical_subnets_json(raw: &str) -> Vec<IpNet> {
    let Ok(items) = serde_json::from_str::<Vec<String>>(raw) else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    for item in items {
        if let Ok(net) = item.trim().parse::<IpNet>() {
            let trunc = net.trunc();
            if trunc.prefix_len() > 0 {
                out.insert(trunc);
            }
        }
    }
    out.into_iter().collect()
}

#[derive(Default)]
struct HostInner {
    demux: Option<Arc<SingleTunDemux>>,
    dialer: Option<Arc<SmoltcpVlanDialer>>,
    attached: BTreeMap<String, mpsc::Sender<Vec<u8>>>,
    active_ipv6_routes: Vec<String>,
    active_min_mtu: Option<u16>,
    overlay: VlanHostOverlay,
}

/// Owns the active `SingleTunDemux`, `SmoltcpVlanDialer`, and attached per-VLAN channels.
#[derive(Default)]
pub struct AndroidVlanHost {
    inner: Mutex<HostInner>,
}

impl AndroidVlanHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a new Android `tun0` descriptor and returns the proxy `ChannelPacketIo`.
    pub fn attach_tun<P>(
        &self,
        tun: P,
        session: &mut ClientSession,
        physical_subnets: &[IpNet],
    ) -> Result<(ChannelPacketIo, ReconcileOutcome)>
    where
        P: PacketIo + Send + 'static,
    {
        self.detach_tun(session);
        let (demux, proxy_io) =
            SingleTunDemux::spawn(tun, DEFAULT_TUN_IPV4, Some(DEFAULT_TUN_IPV6));
        let dialer_rx = demux
            .take_dialer_inbound_rx()
            .expect("fresh demux dialer receiver");
        let dialer = SmoltcpVlanDialer::spawn(demux.dialer_link(), dialer_rx);
        session.set_vlan_tcp_dialer(Some(Arc::clone(&dialer) as _));
        {
            let mut inner = self.inner.lock().expect("android vlan host");
            inner.demux = Some(demux);
            inner.dialer = Some(dialer);
        }
        let outcome = self.reconcile(session, physical_subnets)?;
        Ok((proxy_io, outcome))
    }

    /// Reconciles priority CIDRs, overlay badges, attached VLAN channels, and `DemuxTable`.
    pub fn reconcile(
        &self,
        session: &mut ClientSession,
        physical_subnets: &[IpNet],
    ) -> Result<ReconcileOutcome> {
        let statuses = session.vlan_statuses();
        let status_map: BTreeMap<&str, VlanStatusKind> = statuses
            .iter()
            .map(|s| (s.vlan_id.as_str(), s.status))
            .collect();
        let plan = compute_android_vlan_plan(session.config(), &statuses, physical_subnets);
        session.set_vlan_priority_cidrs(plan.priority_cidrs.clone());
        let peer_pubkey = session.vlan_peer_public_key();

        let mut inner = self.inner.lock().expect("android vlan host");
        inner.overlay.peer_public_key = peer_pubkey;
        inner.overlay.subnet_states = plan.subnet_states;
        inner.overlay.vlan_errors.clear();

        let mut needs_vpn_reload = false;
        if let Some(demux) = inner.demux.clone() {
            let projected = session
                .config()
                .projection
                .as_ref()
                .and_then(|p| p.virtual_lans.as_deref())
                .unwrap_or(&[]);
            let stale_ids: Vec<String> = inner
                .attached
                .keys()
                .filter(|id| {
                    if plan.per_vlan_routes.contains_key(*id) {
                        return false;
                    }
                    let keep_for_backoff = status_map.get(id.as_str()).copied()
                        == Some(VlanStatusKind::BannedBackoff)
                        && session.config().vlan_is_enabled(id)
                        && projected.iter().any(|v| {
                            &v.vlan_id == *id
                                && !v
                                    .dialable_hub_endpoints(&session.config().endpoints)
                                    .is_empty()
                        });
                    !keep_for_backoff
                })
                .cloned()
                .collect();
            for stale_id in stale_ids {
                session.detach_vlan_packet_io(&stale_id);
                inner.attached.remove(&stale_id);
            }

            let mut routes = Vec::new();

            for (vlan_id, cidrs) in &plan.per_vlan_routes {
                let Some(vlan) = projected.iter().find(|v| &v.vlan_id == vlan_id) else {
                    continue;
                };
                let tx = match inner.attached.get(vlan_id) {
                    Some(existing) => existing.clone(),
                    None => {
                        let (vlan_io, tx) = demux.create_vlan_io(vlan_id);
                        if let Err(err) = session.attach_vlan_packet_io(vlan_id, vlan_io) {
                            inner
                                .overlay
                                .vlan_errors
                                .insert(vlan_id.clone(), err.to_string());
                            continue;
                        }
                        inner.attached.insert(vlan_id.clone(), tx.clone());
                        tx
                    }
                };
                let v4: Option<Ipv4Addr> = vlan
                    .virtual_ipv4
                    .as_deref()
                    .and_then(|s| s.parse::<Ipv4Addr>().ok());
                let v6: Option<Ipv6Addr> = vlan
                    .virtual_ipv6
                    .as_deref()
                    .and_then(|s| s.parse::<Ipv6Addr>().ok());
                for &cidr in cidrs {
                    routes.push(DemuxRoute {
                        cidr,
                        vlan_id: vlan_id.clone(),
                        virtual_ipv4: v4,
                        virtual_ipv6: v6,
                        payload_mtu: vlan.payload_mtu,
                        tx: tx.clone(),
                    });
                }
            }
            demux.update_routes(routes);

            if inner.active_ipv6_routes != plan.ipv6_routes
                || inner.active_min_mtu != plan.min_payload_mtu
            {
                needs_vpn_reload = true;
            }
            inner.active_ipv6_routes = plan.ipv6_routes.clone();
            inner.active_min_mtu = plan.min_payload_mtu;
        } else {
            inner.active_ipv6_routes = plan.ipv6_routes.clone();
            inner.active_min_mtu = plan.min_payload_mtu;
        }

        Ok(ReconcileOutcome {
            ipv6_routes: plan.ipv6_routes,
            min_payload_mtu: plan.min_payload_mtu,
            needs_vpn_reload,
            has_enabled_runnable: plan.has_enabled_runnable,
        })
    }

    /// Stops `SingleTunDemux`, `SmoltcpVlanDialer`, and detaches all per-VLAN `PacketIo` ends.
    pub fn detach_tun(&self, session: &mut ClientSession) {
        session.set_vlan_tcp_dialer(None);
        session.set_vlan_priority_cidrs(Vec::new());
        let (demux, dialer, attached_ids) = {
            let mut inner = self.inner.lock().expect("android vlan host");
            let ids: Vec<String> = inner.attached.keys().cloned().collect();
            inner.attached.clear();
            (inner.demux.take(), inner.dialer.take(), ids)
        };
        for id in attached_ids {
            session.detach_vlan_packet_io(&id);
        }
        if let Some(d) = dialer {
            d.shutdown();
        }
        if let Some(x) = demux {
            x.shutdown();
        }
    }

    pub fn overlay(&self) -> VlanHostOverlay {
        self.inner
            .lock()
            .expect("android vlan host")
            .overlay
            .clone()
    }

    pub fn is_attached(&self) -> bool {
        self.inner
            .lock()
            .expect("android vlan host")
            .demux
            .is_some()
    }

    pub fn set_peer_public_key(&self, pubkey: Option<String>) {
        self.inner
            .lock()
            .expect("android vlan host")
            .overlay
            .peer_public_key = pubkey;
    }

    pub fn active_ipv6_and_mtu(&self) -> (Vec<String>, Option<u16>) {
        let inner = self.inner.lock().expect("android vlan host");
        (inner.active_ipv6_routes.clone(), inner.active_min_mtu)
    }
}
