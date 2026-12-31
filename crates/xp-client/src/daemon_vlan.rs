//! Linux / OpenWrt Virtual LAN TUN management, policy routing (`table 101`), and nftables.
//!
//! Pure conflict detection, interface allocation, and nftables rendering stay compiled on all
//! targets so macOS CI/dev machines test the exact OpenWrt policy logic directly.

use crate::config::{ClientConfig, ProjectedVirtualLan, VlanSnatMode};
use anyhow::{Result, bail};
use ipnet::IpNet;
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::sync::Arc;

pub const MAX_LINUX_VLAN_IFACES: usize = 16;
pub const VLAN_ROUTE_TABLE: u32 = 101;
pub const VLAN_RULE_PREF: u32 = 5200;
pub const DEFAULT_OPENWRT_DNS_VIP: &str = "10.99.0.9/32";
pub const DEFAULT_OPENWRT_VIP_SOURCE: &str = "10.99.0.2/32";

/// One Virtual LAN's exported subnet list for `table inet xp_client_vlan` generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlanNftSpec {
    pub iface_name: String,
    pub exported: Vec<(IpNet, VlanSnatMode)>,
}

/// Result of checking one Virtual LAN's prefixes against `br-lan` and OpenWrt DNS VIPs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlanConflictReport {
    pub allowed_virtual_routes: Vec<IpNet>,
    pub allowed_remote_routes: Vec<IpNet>,
    pub conflicts: Vec<String>,
}

/// Allocates a stable `xpv0`..`xpv15` interface name, reusing any existing assignment.
pub fn allocate_vlan_iface_name(
    existing: &BTreeMap<String, String>,
    vlan_id: &str,
) -> Result<String> {
    if let Some(name) = existing.get(vlan_id) {
        return Ok(name.clone());
    }
    for index in 0..MAX_LINUX_VLAN_IFACES {
        let candidate = format!("xpv{index}");
        if !existing.values().any(|used| used == &candidate) {
            return Ok(candidate);
        }
    }
    bail!("all {MAX_LINUX_VLAN_IFACES} Virtual LAN interfaces (xpv0..xpv15) are in use")
}

/// Returns true if two same-family prefixes overlap in either direction.
pub fn prefixes_overlap(left: IpNet, right: IpNet) -> bool {
    match (left.trunc(), right.trunc()) {
        (IpNet::V4(a), IpNet::V4(b)) => a.contains(&b) || b.contains(&a),
        (IpNet::V6(a), IpNet::V6(b)) => a.contains(&b) || b.contains(&a),
        _ => false,
    }
}

/// Detects conflicts against `br-lan` connected subnets and OpenWrt `dns_vip` / `vip_source`.
pub fn check_linux_vlan_conflicts(
    vlan: &ProjectedVirtualLan,
    local_cidrs: &[IpNet],
    reserved_vips: &[IpNet],
) -> VlanConflictReport {
    let mut conflicts = Vec::new();
    let mut allowed_virtual_routes = Vec::new();
    let mut allowed_remote_routes = Vec::new();
    for v_cidr_raw in [
        vlan.virtual_ipv4_cidr.as_deref(),
        vlan.virtual_ipv6_cidr.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let Ok(net) = v_cidr_raw.parse::<IpNet>() else {
            conflicts.push(format!(
                "{}: invalid virtual cidr '{v_cidr_raw}'",
                vlan.vlan_id
            ));
            continue;
        };
        let norm = net.trunc();
        if let Some(hit) = reserved_vips.iter().find(|r| prefixes_overlap(norm, **r)) {
            conflicts.push(format!(
                "{}: virtual cidr {norm} skipped (overlaps reserved vip {hit})",
                vlan.vlan_id
            ));
            continue;
        }
        if let Some(hit) = local_cidrs.iter().find(|l| prefixes_overlap(norm, **l)) {
            conflicts.push(format!(
                "{}: virtual cidr {norm} skipped (overlaps local subnet {hit})",
                vlan.vlan_id
            ));
            continue;
        }
        allowed_virtual_routes.push(norm);
    }
    for remote in &vlan.remote_subnets {
        let Ok(net) = remote.cidr.parse::<IpNet>() else {
            conflicts.push(format!(
                "{}: invalid remote subnet '{}'",
                vlan.vlan_id, remote.cidr
            ));
            continue;
        };
        let norm = net.trunc();
        if let Some(hit) = reserved_vips.iter().find(|r| prefixes_overlap(norm, **r)) {
            conflicts.push(format!(
                "{}: remote subnet {norm} skipped (overlaps reserved vip {hit})",
                vlan.vlan_id
            ));
            continue;
        }
        if let Some(hit) = local_cidrs.iter().find(|l| prefixes_overlap(norm, **l)) {
            conflicts.push(format!(
                "{}: remote subnet {norm} skipped (overlaps local subnet {hit})",
                vlan.vlan_id
            ));
            continue;
        }
        allowed_remote_routes.push(norm);
    }
    VlanConflictReport {
        allowed_virtual_routes,
        allowed_remote_routes,
        conflicts,
    }
}

/// Renders the exclusive `table inet xp_client_vlan` nftables ruleset for exported subnets.
///
/// Matches `(iifname xpvN, daddr <exported_cidr>, oifname != xpvN)` so distinct VLANs sharing
/// the same exported CIDR can mix `masquerade` and `preserve_source` cleanly, and site-to-site
/// traffic `exported_A -> exported_B` is SNAT'd when `masquerade` is configured.
pub fn render_nft_vlan_table(specs: &[VlanNftSpec], has_fw4: bool) -> Option<String> {
    if !specs.iter().any(|spec| !spec.exported.is_empty()) {
        return None;
    }
    let mut out = String::from("table inet xp_client_vlan {\n");
    let mut masq_rules = Vec::new();
    let mut fwd_rules = Vec::new();
    for spec in specs {
        let iface = &spec.iface_name;
        for (net, mode) in &spec.exported {
            let (daddr_match, saddr_match) = match net {
                IpNet::V4(_) => (format!("ip daddr {net}"), format!("ip saddr {net}")),
                IpNet::V6(_) => (format!("ip6 daddr {net}"), format!("ip6 saddr {net}")),
            };
            if *mode == VlanSnatMode::Masquerade {
                masq_rules.push(format!(
                    "        iifname \"{iface}\" {daddr_match} oifname != \"{iface}\" masquerade"
                ));
            }
            if !has_fw4 {
                fwd_rules.push(format!("        iifname \"{iface}\" {daddr_match} accept"));
                fwd_rules.push(format!("        {saddr_match} oifname \"{iface}\" accept"));
            }
        }
    }
    if !masq_rules.is_empty() {
        out.push_str(concat!(
            "    chain postrouting {\n",
            "        type nat hook postrouting priority srcnat; policy accept;\n",
        ));
        for rule in masq_rules {
            out.push_str(&rule);
            out.push('\n');
        }
        out.push_str("    }\n");
    }
    if !has_fw4 && !fwd_rules.is_empty() {
        out.push_str(concat!(
            "    chain forward {\n",
            "        type filter hook forward priority filter; policy accept;\n",
        ));
        out.push_str("        ct state established,related accept\n");
        for rule in fwd_rules {
            out.push_str(&rule);
            out.push('\n');
        }
        out.push_str("    }\n");
    }
    out.push_str("}\n");
    Some(out)
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use crate::control::{self, Operation};
    use crate::packet_io::linux::create_with_addresses;
    use crate::vlan::VlanStatusKind;
    use anyhow::Context;
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use tokio::sync::Mutex;

    struct MasterVlanTun {
        iface_name: String,
        mtu: u16,
        fd: OwnedFd,
        v4: Option<(std::net::Ipv4Addr, u8)>,
        v6: Option<(std::net::Ipv6Addr, u8)>,
    }

    #[derive(Default)]
    struct HostInner {
        tuns: BTreeMap<String, MasterVlanTun>,
        suspended_ids: BTreeSet<String>,
        last_refresh_at: BTreeMap<String, Instant>,
    }

    /// Root-side owner of master `xpvN` fds, `table 101`, `pref 5200`, and `xp_client_vlan`.
    #[derive(Default)]
    pub(crate) struct DaemonVlanHost {
        inner: Mutex<HostInner>,
    }

    impl DaemonVlanHost {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) async fn sync_with_core(
            &self,
            config: &ClientConfig,
            control_socket: &Path,
        ) -> Result<()> {
            let vlans = config
                .projection
                .as_ref()
                .and_then(|proj| proj.virtual_lans.as_deref())
                .unwrap_or(&[]);
            let mut inner = self.inner.lock().await;
            let mut active_ids = BTreeSet::new();
            let mut existing_names: BTreeMap<String, String> = inner
                .tuns
                .iter()
                .map(|(k, v)| (k.clone(), v.iface_name.clone()))
                .collect();
            let local_cidrs = discover_lan_cidrs();
            let reserved_vips = default_reserved_vips();

            for vlan in vlans {
                if !config.vlan_is_enabled(&vlan.vlan_id)
                    || vlan.dialable_hub_endpoints(&config.endpoints).is_empty()
                {
                    continue;
                }
                let v4 = vlan.virtual_ipv4_with_prefix()?;
                let v6 = vlan.virtual_ipv6_with_prefix()?;
                let iface_name = allocate_vlan_iface_name(&existing_names, &vlan.vlan_id)?;
                existing_names.insert(vlan.vlan_id.clone(), iface_name.clone());
                active_ids.insert(vlan.vlan_id.clone());

                let needs_create = inner.tuns.get(&vlan.vlan_id).is_none_or(|cur| {
                    cur.iface_name != iface_name
                        || cur.mtu != vlan.payload_mtu
                        || cur.v4 != v4
                        || cur.v6 != v6
                });
                if needs_create {
                    let fd =
                        create_with_addresses(&iface_name, usize::from(vlan.payload_mtu), v4, v6)
                            .with_context(|| format!("create {iface_name} for {}", vlan.vlan_id))?;
                    let reply = control::request_with_fd(
                        control_socket,
                        Operation::AttachVlanTun {
                            vlan_id: vlan.vlan_id.clone(),
                            iface_name: iface_name.clone(),
                            mtu: vlan.payload_mtu,
                        },
                        Some(fd.as_raw_fd()),
                    )
                    .await?;
                    anyhow::ensure!(
                        reply.ok,
                        "attach_vlan_tun {} failed: {}",
                        vlan.vlan_id,
                        reply.error.unwrap_or_default()
                    );
                    inner.tuns.insert(
                        vlan.vlan_id.clone(),
                        MasterVlanTun {
                            iface_name: iface_name.clone(),
                            mtu: vlan.payload_mtu,
                            fd,
                            v4,
                            v6,
                        },
                    );
                }

                let conflicts = check_linux_vlan_conflicts(vlan, &local_cidrs, &reserved_vips);
                for warning in conflicts.conflicts {
                    eprintln!("xp-client vlan conflict: {warning}");
                }
            }

            let removed: Vec<String> = inner
                .tuns
                .keys()
                .filter(|id| !active_ids.contains(*id))
                .cloned()
                .collect();
            for id in removed {
                let _ = control::request(
                    control_socket,
                    Operation::DetachVlanTun {
                        vlan_id: id.clone(),
                    },
                )
                .await;
                inner.tuns.remove(&id);
                inner.suspended_ids.remove(&id);
            }
            inner.suspended_ids.retain(|id| active_ids.contains(id));
            recompute_routes_and_nft(config, &inner, &local_cidrs, &reserved_vips)?;
            Ok(())
        }

        pub(crate) async fn reattach_all_to_core(&self, control_socket: &Path) -> Result<()> {
            let inner = self.inner.lock().await;
            for (vlan_id, tun) in &inner.tuns {
                let reply = control::request_with_fd(
                    control_socket,
                    Operation::AttachVlanTun {
                        vlan_id: vlan_id.clone(),
                        iface_name: tun.iface_name.clone(),
                        mtu: tun.mtu,
                    },
                    Some(tun.fd.as_raw_fd()),
                )
                .await?;
                if !reply.ok {
                    eprintln!(
                        "xp-client: reattach {vlan_id} failed: {}",
                        reply.error.unwrap_or_default()
                    );
                }
            }
            Ok(())
        }

        pub(crate) async fn reconcile_vlan_status(
            &self,
            config: &ClientConfig,
            control_socket: &Path,
            vlan_id: &str,
            status: VlanStatusKind,
        ) -> bool {
            let mut inner = self.inner.lock().await;
            let mut changed = false;
            match status {
                VlanStatusKind::Revoked | VlanStatusKind::MissingHubMembership => {
                    if inner.tuns.contains_key(vlan_id) {
                        let _ = control::request(
                            control_socket,
                            Operation::DetachVlanTun {
                                vlan_id: vlan_id.to_owned(),
                            },
                        )
                        .await;
                        inner.tuns.remove(vlan_id);
                        changed = true;
                    }
                    changed |= inner.suspended_ids.remove(vlan_id);
                }
                VlanStatusKind::BannedBackoff => {
                    if inner.tuns.contains_key(vlan_id)
                        && inner.suspended_ids.insert(vlan_id.to_owned())
                    {
                        changed = true;
                    }
                }
                VlanStatusKind::Connected => {
                    changed |= inner.suspended_ids.remove(vlan_id);
                }
                _ => {}
            }
            if changed {
                let local_cidrs = discover_lan_cidrs();
                let reserved_vips = default_reserved_vips();
                let _ = recompute_routes_and_nft(config, &inner, &local_cidrs, &reserved_vips);
            }
            if !matches!(
                status,
                VlanStatusKind::Revoked | VlanStatusKind::BannedBackoff
            ) {
                return false;
            }
            let now = Instant::now();
            match inner.last_refresh_at.get(vlan_id) {
                Some(prev) if now.duration_since(*prev) < Duration::from_secs(30) => false,
                _ => {
                    inner.last_refresh_at.insert(vlan_id.to_owned(), now);
                    true
                }
            }
        }

        pub(crate) async fn teardown_all(&self) {
            clear_policy_routes();
            delete_nft_table();
            let mut inner = self.inner.lock().await;
            inner.tuns.clear();
            inner.suspended_ids.clear();
        }
    }

    fn default_reserved_vips() -> Vec<IpNet> {
        [DEFAULT_OPENWRT_DNS_VIP, DEFAULT_OPENWRT_VIP_SOURCE]
            .into_iter()
            .filter_map(|s| s.parse().ok())
            .collect()
    }

    fn discover_lan_cidrs() -> Vec<IpNet> {
        let mut out = Vec::new();
        for family in ["-4", "-6"] {
            let Ok(output) = Command::new("ip")
                .args([family, "route", "show", "dev", "br-lan", "proto", "kernel"])
                .output()
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if let Some(token) = line.split_whitespace().next()
                    && let Ok(net) = token.parse::<IpNet>()
                {
                    out.push(net);
                }
            }
        }
        out
    }

    fn recompute_routes_and_nft(
        config: &ClientConfig,
        inner: &HostInner,
        local_cidrs: &[IpNet],
        reserved_vips: &[IpNet],
    ) -> Result<()> {
        let vlans = config
            .projection
            .as_ref()
            .and_then(|proj| proj.virtual_lans.as_deref())
            .unwrap_or(&[]);
        let has_v6_routes = apply_policy_routes(
            &inner.tuns,
            &inner.suspended_ids,
            vlans,
            local_cidrs,
            reserved_vips,
            config,
        )?;
        let mut need_v4_fwd = false;
        let mut need_v6_fwd = has_v6_routes;
        let mut nft_specs = Vec::new();
        for vlan in vlans {
            if inner.suspended_ids.contains(&vlan.vlan_id) {
                continue;
            }
            let Some(tun) = inner.tuns.get(&vlan.vlan_id) else {
                continue;
            };
            let mut exported = Vec::new();
            for sub in &vlan.exported_subnets {
                let net: IpNet = sub.cidr.parse()?;
                match net {
                    IpNet::V4(_) => need_v4_fwd = true,
                    IpNet::V6(_) => need_v6_fwd = true,
                }
                exported.push((net, sub.snat_mode));
            }
            if !exported.is_empty() {
                nft_specs.push(VlanNftSpec {
                    iface_name: tun.iface_name.clone(),
                    exported,
                });
            }
        }
        apply_forwarding_and_nft(need_v4_fwd, need_v6_fwd, &nft_specs)
    }

    fn apply_policy_routes(
        tuns: &BTreeMap<String, MasterVlanTun>,
        suspended_ids: &BTreeSet<String>,
        vlans: &[ProjectedVirtualLan],
        local_cidrs: &[IpNet],
        reserved_vips: &[IpNet],
        config: &ClientConfig,
    ) -> Result<bool> {
        clear_policy_routes();
        if tuns.is_empty() {
            return Ok(false);
        }
        let table = VLAN_ROUTE_TABLE.to_string();
        let pref = VLAN_RULE_PREF.to_string();
        let mut has_v4 = false;
        let mut has_v6 = false;
        for vlan in vlans {
            if suspended_ids.contains(&vlan.vlan_id) {
                continue;
            }
            let Some(tun) = tuns.get(&vlan.vlan_id) else {
                continue;
            };
            let report = check_linux_vlan_conflicts(vlan, local_cidrs, reserved_vips);
            let mut nets = Vec::new();
            for net in report.allowed_virtual_routes {
                if config.vlan_virtual_cidr_mounted(&vlan.vlan_id, &net.to_string()) {
                    nets.push(net);
                }
            }
            for net in report.allowed_remote_routes {
                if config.vlan_subnet_mounted(&vlan.vlan_id, &net.to_string()) {
                    nets.push(net);
                }
            }
            for net in nets {
                let family = match net {
                    IpNet::V4(_) => {
                        has_v4 = true;
                        "-4"
                    }
                    IpNet::V6(_) => {
                        has_v6 = true;
                        "-6"
                    }
                };
                let _ = Command::new("ip")
                    .args([
                        family,
                        "route",
                        "add",
                        &net.to_string(),
                        "dev",
                        &tun.iface_name,
                        "table",
                        &table,
                    ])
                    .status();
            }
        }
        if has_v4 {
            let _ = Command::new("ip")
                .args(["-4", "rule", "add", "pref", &pref, "lookup", &table])
                .status();
        }
        if has_v6 {
            let _ = Command::new("ip")
                .args(["-6", "rule", "add", "pref", &pref, "lookup", &table])
                .status();
        }
        Ok(has_v6)
    }

    fn clear_policy_routes() {
        let table = VLAN_ROUTE_TABLE.to_string();
        let pref = VLAN_RULE_PREF.to_string();
        let _ = Command::new("ip")
            .args(["-4", "rule", "del", "pref", &pref])
            .status();
        let _ = Command::new("ip")
            .args(["-6", "rule", "del", "pref", &pref])
            .status();
        let _ = Command::new("ip")
            .args(["-4", "route", "flush", "table", &table])
            .status();
        let _ = Command::new("ip")
            .args(["-6", "route", "flush", "table", &table])
            .status();
    }

    fn apply_forwarding_and_nft(need_v4: bool, need_v6: bool, specs: &[VlanNftSpec]) -> Result<()> {
        if need_v4 {
            let _ = std::fs::write("/proc/sys/net/ipv4/ip_forward", "1");
        }
        if need_v6 {
            let _ = std::fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1");
        }
        delete_nft_table();
        let has_fw4 = Path::new("/sbin/fw4").exists() || Path::new("/usr/sbin/fw4").exists();
        let Some(script) = render_nft_vlan_table(specs, has_fw4) else {
            return Ok(());
        };
        let mut child = Command::new("nft")
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .context("spawn nft")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(script.as_bytes())?;
        }
        let status = child.wait()?;
        anyhow::ensure!(
            status.success(),
            "nft failed applying table inet xp_client_vlan"
        );
        Ok(())
    }

    fn delete_nft_table() {
        let _ = Command::new("nft")
            .args(["delete", "table", "inet", "xp_client_vlan"])
            .status();
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::*;
    use crate::vlan::VlanStatusKind;
    use std::path::Path;

    #[derive(Default)]
    pub(crate) struct DaemonVlanHost;

    impl DaemonVlanHost {
        pub(crate) fn new() -> Self {
            Self
        }

        pub(crate) async fn sync_with_core(
            &self,
            _config: &ClientConfig,
            _control_socket: &Path,
        ) -> Result<()> {
            Ok(())
        }

        pub(crate) async fn reattach_all_to_core(&self, _control_socket: &Path) -> Result<()> {
            Ok(())
        }

        pub(crate) async fn reconcile_vlan_status(
            &self,
            _config: &ClientConfig,
            _control_socket: &Path,
            _vlan_id: &str,
            _status: VlanStatusKind,
        ) -> bool {
            false
        }

        pub(crate) async fn teardown_all(&self) {}
    }
}

pub(crate) use platform::DaemonVlanHost;

/// Ensures `config.json` has a canonical Ed25519 peer seed and appends identity headers.
pub(crate) fn append_vlan_pull_headers(
    config_path: &std::path::Path,
    headers: &mut Vec<(String, String)>,
) {
    let Ok(mut cfg) = ClientConfig::load_unvalidated(config_path) else {
        return;
    };
    let had_key = cfg.vlan_peer_private_key.is_some();
    if let Ok(seed) = crate::vlan_config::ensure_vlan_peer_key(&mut cfg) {
        if !had_key {
            let _ = crate::store::save(config_path, &cfg);
        }
        if let Ok(extra) =
            crate::vlan_config::vlan_pull_headers(&seed, cfg.vlan_peer_name.as_deref())
        {
            headers.extend(extra);
        }
    }
}

/// Watches core Virtual LAN statuses to drop routes promptly on revoke/ban/missing-hub.
pub(crate) fn spawn_vlan_monitor(state: Arc<crate::daemon::DaemonState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if state.stopping.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            let Some(reply) = state.core_status().await else {
                continue;
            };
            let Some(vlans) = reply.virtual_lans else {
                continue;
            };
            let Ok(cfg) = ClientConfig::load_unvalidated(&state.config_path) else {
                continue;
            };
            let mut should_replan = false;
            for entry in vlans {
                if state
                    .vlan_host
                    .reconcile_vlan_status(
                        &cfg,
                        &state.control_socket,
                        &entry.vlan_id,
                        entry.status,
                    )
                    .await
                {
                    should_replan = true;
                }
            }
            if should_replan {
                state.refresher.replan().await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProjectedExportedSubnet, ProjectedRemoteSubnet};

    fn sample_vlan(remote: &str) -> ProjectedVirtualLan {
        ProjectedVirtualLan {
            cluster_id: "c1".into(),
            user_id: "u1".into(),
            vlan_id: "home".into(),
            name: "Home".into(),
            virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
            virtual_ipv6_cidr: Some("fd7a:115c:a1e0:10::/64".into()),
            peer_id: "p1".into(),
            virtual_ipv4: Some("100.64.10.2".into()),
            virtual_ipv6: Some("fd7a:115c:a1e0:10::2".into()),
            hub_node_id: "hub-1".into(),
            hub_endpoint_ids: vec!["ep-1".into()],
            exported_subnets: vec![ProjectedExportedSubnet {
                cidr: "192.168.31.0/24".into(),
                snat_mode: VlanSnatMode::Masquerade,
            }],
            remote_subnets: vec![ProjectedRemoteSubnet {
                cidr: remote.into(),
                label: Some("office".into()),
                peer_id: "p2".into(),
            }],
            payload_mtu: 1380,
        }
    }

    #[test]
    fn allocates_lowest_free_xpv_and_reuses_existing() {
        let mut map = BTreeMap::new();
        let a = allocate_vlan_iface_name(&map, "vlan-a").unwrap();
        assert_eq!(a, "xpv0");
        map.insert("vlan-a".into(), a);
        assert_eq!(allocate_vlan_iface_name(&map, "vlan-a").unwrap(), "xpv0");
        let b = allocate_vlan_iface_name(&map, "vlan-b").unwrap();
        assert_eq!(b, "xpv1");
    }

    #[test]
    fn conflict_check_skips_br_lan_and_openwrt_dns_vip_overlaps() {
        let local = vec!["192.168.31.0/24".parse().unwrap()];
        let reserved = vec![
            DEFAULT_OPENWRT_DNS_VIP.parse().unwrap(),
            DEFAULT_OPENWRT_VIP_SOURCE.parse().unwrap(),
        ];
        let hit_lan =
            check_linux_vlan_conflicts(&sample_vlan("192.168.31.0/24"), &local, &reserved);
        assert!(hit_lan.allowed_remote_routes.is_empty());
        assert!(!hit_lan.conflicts.is_empty());

        let hit_vip = check_linux_vlan_conflicts(&sample_vlan("10.99.0.0/24"), &local, &reserved);
        assert!(hit_vip.allowed_remote_routes.is_empty());
        assert!(hit_vip.conflicts.iter().any(|c| c.contains("10.99.0.9/32")));

        let clean = check_linux_vlan_conflicts(&sample_vlan("10.10.0.0/24"), &local, &reserved);
        assert_eq!(clean.allowed_virtual_routes.len(), 2);
        assert_eq!(clean.allowed_remote_routes.len(), 1);
        assert!(clean.conflicts.is_empty());

        let mut virtual_overlap = sample_vlan("10.10.0.0/24");
        virtual_overlap.virtual_ipv4_cidr = Some("10.99.0.0/24".into());
        let hit_virtual = check_linux_vlan_conflicts(&virtual_overlap, &local, &reserved);
        assert_eq!(
            hit_virtual.allowed_virtual_routes,
            vec!["fd7a:115c:a1e0:10::/64".parse().unwrap()]
        );
        assert!(
            hit_virtual
                .conflicts
                .iter()
                .any(|c| c.contains("virtual cidr 10.99.0.0/24 skipped"))
        );

        let mut local_virtual_overlap = sample_vlan("10.10.0.0/24");
        local_virtual_overlap.virtual_ipv4_cidr = Some("192.168.31.1/24".into());
        let hit_local_virtual =
            check_linux_vlan_conflicts(&local_virtual_overlap, &local, &reserved);
        assert_eq!(
            hit_local_virtual.allowed_virtual_routes,
            vec!["fd7a:115c:a1e0:10::/64".parse().unwrap()]
        );
        assert!(
            hit_local_virtual
                .conflicts
                .iter()
                .any(|c| c.contains("virtual cidr 192.168.31.0/24 skipped"))
        );
    }

    #[test]
    fn nft_table_isolates_masquerade_and_preserve_source_per_xpv() {
        let specs = vec![
            VlanNftSpec {
                iface_name: "xpv0".into(),
                exported: vec![("192.168.31.0/24".parse().unwrap(), VlanSnatMode::Masquerade)],
            },
            VlanNftSpec {
                iface_name: "xpv1".into(),
                exported: vec![(
                    "192.168.31.0/24".parse().unwrap(),
                    VlanSnatMode::PreserveSource,
                )],
            },
        ];
        let fw4 = render_nft_vlan_table(&specs, true).unwrap();
        assert!(fw4.contains("table inet xp_client_vlan"));
        assert!(
            fw4.contains(
                "iifname \"xpv0\" ip daddr 192.168.31.0/24 oifname != \"xpv0\" masquerade"
            )
        );
        assert!(!fw4.contains("iifname \"xpv1\" ip daddr 192.168.31.0/24"));
        assert!(!fw4.contains("chain forward"));

        let plain = render_nft_vlan_table(&specs, false).unwrap();
        assert!(plain.contains("chain forward"));
        assert!(plain.contains("ct state established,related accept"));
        assert!(plain.contains("iifname \"xpv1\" ip daddr 192.168.31.0/24 accept"));
        assert!(render_nft_vlan_table(&[], false).is_none());
    }
}
