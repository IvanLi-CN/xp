//! macOS Virtual LAN `utun` interface config, strict route ownership, and mount planner.

use crate::system_proxy::CommandRunner;
use anyhow::{Context, Result, bail, ensure};
use ipnet::{IpNet, Ipv6Net};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use xp_client::config::ClientConfig;
use xp_client::vlan::{VlanRuntimeStatus, VlanStatusKind};
use xp_client_ui::platform::VlanSubnetHostState;
use xp_proxy_core::vlan_wire::{VLAN_MAX_PAYLOAD_MTU, VLAN_MIN_PAYLOAD_MTU, validate_vlan_id};

/// Global proxy TUN point-to-point subnet (`10.0.0.2 <-> 10.0.0.1`).
///
/// While global TUN Mode is active, any Virtual LAN CIDR overlapping this range is suspended from
/// kernel route injection so `10.0.0.1` resolver VIP traffic is never hijacked.
pub const GLOBAL_TUN_CONFLICT_CIDR: &str = "10.0.0.0/30";

/// Address and MTU parameters applied to one dedicated Virtual LAN `utunN` interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlanInterfaceConfig {
    pub vlan_id: String,
    pub mtu: u16,
    pub virtual_ipv4: Option<(Ipv4Addr, u8)>,
    pub virtual_ipv6: Option<(Ipv6Addr, u8)>,
}

impl VlanInterfaceConfig {
    pub fn validate(&self) -> Result<()> {
        validate_vlan_id(&self.vlan_id).map_err(|err| anyhow::anyhow!("vlan_id: {err}"))?;
        ensure!(
            (VLAN_MIN_PAYLOAD_MTU..=VLAN_MAX_PAYLOAD_MTU).contains(&self.mtu),
            "mtu {} is outside {VLAN_MIN_PAYLOAD_MTU}..={VLAN_MAX_PAYLOAD_MTU}",
            self.mtu
        );
        if let Some((_, prefix)) = self.virtual_ipv4 {
            ensure!(prefix <= 32, "invalid IPv4 prefix length {prefix}");
        }
        if let Some((_, prefix)) = self.virtual_ipv6 {
            ensure!(prefix <= 128, "invalid IPv6 prefix length {prefix}");
        }
        ensure!(
            self.virtual_ipv4.is_some() || self.virtual_ipv6.is_some(),
            "at least one virtual address family is required"
        );
        Ok(())
    }

    /// Returns the truncated IPv6 prefix network configured on the `utunN` interface, if any.
    pub fn virtual_ipv6_net(&self) -> Option<IpNet> {
        let (ip, prefix) = self.virtual_ipv6?;
        Ipv6Net::new(ip, prefix)
            .ok()
            .map(|net| IpNet::V6(net.trunc()))
    }
}

/// Exact same-family prefix intersection check (equal, subnet, or supernet).
pub fn nets_overlap(a: IpNet, b: IpNet) -> bool {
    match (a.trunc(), b.trunc()) {
        (IpNet::V4(na), IpNet::V4(nb)) => na.contains(&nb) || nb.contains(&na),
        (IpNet::V6(na), IpNet::V6(nb)) => na.contains(&nb) || nb.contains(&na),
        _ => false,
    }
}

/// Strictly parses, truncates, sorts, and deduplicates CIDR route strings.
///
/// Refuses default-covering prefixes (`0.0.0.0/0` and `::/0`) so Virtual LAN mounts can never
/// hijack the host default route.
pub fn parse_and_normalize_routes(routes: &[String]) -> Result<Vec<IpNet>> {
    let mut set = BTreeSet::new();
    for raw in routes {
        let trimmed = raw.trim();
        let net: IpNet = trimmed
            .parse()
            .with_context(|| format!("invalid VLAN route CIDR '{trimmed}'"))?;
        let truncated = net.trunc();
        if truncated.prefix_len() == 0 {
            bail!("default-covering route '{truncated}' is forbidden for Virtual LAN mounts");
        }
        set.insert(truncated);
    }
    Ok(set.into_iter().collect())
}

fn route_family_flag(net: IpNet) -> Option<&'static str> {
    match net {
        IpNet::V4(_) => None,
        IpNet::V6(_) => Some("-inet6"),
    }
}

fn parse_lookup_ip(raw: &str) -> Option<IpAddr> {
    let bare = raw.split('%').next().unwrap_or(raw).trim();
    bare.parse::<IpAddr>().ok()
}

fn parse_mask_ip(raw: &str, family_v6: bool) -> Option<IpAddr> {
    let bare = raw.split('%').next().unwrap_or(raw).trim();
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return Some(ip);
    }
    if family_v6 {
        return bare.parse::<Ipv6Addr>().ok().map(IpAddr::V6);
    }
    if let Some(hex) = bare.strip_prefix("0x").or_else(|| bare.strip_prefix("0X"))
        && let Ok(val) = u32::from_str_radix(hex, 16)
    {
        return Some(IpAddr::V4(Ipv4Addr::from(val)));
    }
    None
}

/// Checks whether the exact CIDR route is currently owned by `own_utun_name`.
pub fn route_owned_by_utun(runner: &dyn CommandRunner, net: IpNet, own_utun_name: &str) -> bool {
    if own_utun_name.is_empty() {
        return false;
    }
    let net = net.trunc();
    let cidr = net.to_string();
    let mut args = vec!["-n", "get"];
    if let Some(flag) = route_family_flag(net) {
        args.push(flag);
    }
    args.push("-net");
    args.push(&cidr);
    let Ok(out) = runner.run("/sbin/route", &args) else {
        return false;
    };
    let Some(entry) = crate::net_route::parse_route_entry(&out) else {
        return false;
    };
    if entry.interface != own_utun_name {
        return false;
    }
    let Some(dest_raw) = entry.destination.as_deref() else {
        return false;
    };
    let Some(dest_ip) = parse_lookup_ip(dest_raw) else {
        return false;
    };
    if dest_ip != net.network() {
        return false;
    }
    if let Some(mask_raw) = entry.mask.as_deref() {
        let Some(mask_ip) = parse_mask_ip(mask_raw, matches!(net, IpNet::V6(_))) else {
            return false;
        };
        if mask_ip != net.netmask() {
            return false;
        }
    }
    true
}

/// Deletes a dual-stack VLAN route ONLY when `route -n get` confirms ownership by `own_utun_name`.
pub fn delete_owned_vlan_route(
    runner: &dyn CommandRunner,
    net: IpNet,
    own_utun_name: &str,
) -> bool {
    if !route_owned_by_utun(runner, net, own_utun_name) {
        return false;
    }
    let cidr = net.trunc().to_string();
    let mut args = vec!["-n", "delete"];
    if let Some(flag) = route_family_flag(net) {
        args.push(flag);
    }
    args.push("-net");
    args.push(&cidr);
    args.push("-interface");
    args.push(own_utun_name);
    runner.run("/sbin/route", &args).is_ok()
}

fn add_vlan_route(runner: &dyn CommandRunner, net: IpNet, utun_name: &str) -> Result<()> {
    let cidr = net.trunc().to_string();
    let mut args = vec!["-n", "add"];
    if let Some(flag) = route_family_flag(net) {
        args.push(flag);
    }
    args.push("-net");
    args.push(&cidr);
    args.push("-interface");
    args.push(utun_name);
    match runner.run("/sbin/route", &args) {
        Ok(_) => Ok(()),
        Err(err) => {
            // Darwin automatically inserts a connected route for the configured IPv6 prefix.
            if route_owned_by_utun(runner, net, utun_name) {
                Ok(())
            } else {
                Err(err).with_context(|| format!("add VLAN route {cidr} on {utun_name}"))
            }
        }
    }
}

/// Configures addresses and MTU on a dedicated VLAN `utunN` and installs requested routes.
///
/// Never installs `DARWIN_TUN_IPV4_ROUTES`, modifies `networksetup`, or registers global DNS.
pub fn apply_vlan_interface_and_routes(
    runner: &dyn CommandRunner,
    utun_name: &str,
    cfg: &VlanInterfaceConfig,
    routes: &[IpNet],
) -> Result<()> {
    cfg.validate()?;
    let mtu_s = cfg.mtu.to_string();
    if let Some((v4, _prefix)) = cfg.virtual_ipv4 {
        let addr = v4.to_string();
        runner.run(
            "/sbin/ifconfig",
            &[
                utun_name,
                "inet",
                &addr,
                &addr,
                "netmask",
                "255.255.255.255",
                "mtu",
                &mtu_s,
                "up",
            ],
        )?;
    }
    if let Some((v6, prefix)) = cfg.virtual_ipv6 {
        let addr_prefix = format!("{v6}/{prefix}");
        runner.run(
            "/sbin/ifconfig",
            &[utun_name, "inet6", &addr_prefix, "mtu", &mtu_s, "up"],
        )?;
    }
    if let Some(v6_net) = cfg.virtual_ipv6_net()
        && !routes.iter().any(|net| net.trunc() == v6_net)
    {
        let _ = delete_owned_vlan_route(runner, v6_net, utun_name);
    }
    let mut added = Vec::new();
    for &net in routes {
        if let Err(err) = add_vlan_route(runner, net, utun_name) {
            rollback_vlan_routes(runner, utun_name, &added);
            return Err(err);
        }
        added.push(net);
    }
    Ok(())
}

/// Diff-only update of routes owned by `utun_name` without tearing down the interface.
pub fn sync_vlan_routes(
    runner: &dyn CommandRunner,
    utun_name: &str,
    current: &[IpNet],
    desired: &[IpNet],
    virtual_ipv6_net: Option<IpNet>,
) -> Result<Vec<IpNet>> {
    let cur_set: BTreeSet<IpNet> = current.iter().map(|n| n.trunc()).collect();
    let des_set: BTreeSet<IpNet> = desired.iter().map(|n| n.trunc()).collect();
    for net in cur_set.difference(&des_set) {
        let _ = delete_owned_vlan_route(runner, *net, utun_name);
    }
    if let Some(v6_net) = virtual_ipv6_net.map(|n| n.trunc())
        && !des_set.contains(&v6_net)
    {
        let _ = delete_owned_vlan_route(runner, v6_net, utun_name);
    }
    let mut added = Vec::new();
    for net in des_set.difference(&cur_set) {
        if let Err(err) = add_vlan_route(runner, *net, utun_name) {
            rollback_vlan_routes(runner, utun_name, &added);
            return Err(err);
        }
        added.push(*net);
    }
    Ok(des_set.into_iter().collect())
}

/// Removes every owned CIDR route on `utun_name` without touching global proxy/DNS state.
pub fn rollback_vlan_routes(runner: &dyn CommandRunner, utun_name: &str, owned: &[IpNet]) {
    for &net in owned {
        let _ = delete_owned_vlan_route(runner, net, utun_name);
    }
}

/// Computed route mount, conflict guard, and bypass-domain plan across all projected VLANs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VlanMountPlan {
    pub per_vlan_routes: BTreeMap<String, Vec<String>>,
    pub subnet_states: BTreeMap<(String, String), VlanSubnetHostState>,
    pub priority_cidrs: Vec<IpNet>,
    pub extra_bypass_domains: Vec<String>,
}

/// Computes deterministic per-VLAN kernel routes and conflict guards.
pub fn compute_vlan_mount_plan(
    config: &ClientConfig,
    statuses: &[VlanRuntimeStatus],
    physical_subnets: &[IpNet],
    global_tun_active: bool,
) -> VlanMountPlan {
    let mut plan = VlanMountPlan::default();
    let Some(vlans) = config
        .projection
        .as_ref()
        .and_then(|proj| proj.virtual_lans.as_deref())
    else {
        return plan;
    };

    let mut local_conflicts: Vec<IpNet> = physical_subnets.iter().map(|n| n.trunc()).collect();
    if global_tun_active && let Ok(tun_net) = GLOBAL_TUN_CONFLICT_CIDR.parse::<IpNet>() {
        local_conflicts.push(tun_net.trunc());
    }

    let status_map: BTreeMap<&str, VlanStatusKind> = statuses
        .iter()
        .map(|s| (s.vlan_id.as_str(), s.status))
        .collect();

    let mut sorted_vlans: Vec<_> = vlans.iter().collect();
    sorted_vlans.sort_by(|a, b| a.vlan_id.cmp(&b.vlan_id));

    let mut claimed_kernel_nets: Vec<IpNet> = Vec::new();
    let mut priority_set: BTreeSet<IpNet> = BTreeSet::new();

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
        let blocked_status = matches!(
            status_map.get(vlan.vlan_id.as_str()).copied(),
            Some(
                VlanStatusKind::Revoked
                    | VlanStatusKind::MissingHubMembership
                    | VlanStatusKind::BannedBackoff
            )
        );
        let runnable = enabled && has_hub && !blocked_status;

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
            if local_conflicts.iter().any(|c| nets_overlap(net, *c)) {
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::SuspendedLocalOverlap);
                priority_set.insert(net);
            } else if claimed_kernel_nets.iter().any(|c| nets_overlap(net, *c)) {
                plan.subnet_states
                    .insert(key, VlanSubnetHostState::CrossVlanConflict);
            } else {
                plan.subnet_states.insert(key, VlanSubnetHostState::Mounted);
                claimed_kernel_nets.push(net);
                routes_for_vlan.insert(net);
                priority_set.insert(net);
            }
        }
        if runnable {
            plan.per_vlan_routes.insert(
                vlan.vlan_id.clone(),
                routes_for_vlan.into_iter().map(|n| n.to_string()).collect(),
            );
        }
    }

    plan.priority_cidrs = priority_set.into_iter().collect();
    plan.extra_bypass_domains = plan
        .priority_cidrs
        .iter()
        .map(ToString::to_string)
        .collect();
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipnet::Ipv4Net;
    use std::sync::Mutex;
    use xp_client::config::{
        ClientConfig, DnsConfig, Endpoint, LimitsConfig, ProjectedRemoteSubnet,
        ProjectedVirtualLan, ProjectionState, ServerConfig, TransportConfig, TunConfig,
    };
    use xp_client::vlan_config::VlanMountPrefs;

    type LookupReplyFn = Box<dyn Fn(&[&str]) -> Result<String> + Send + Sync>;

    struct RouteScriptRunner {
        lookup_reply: LookupReplyFn,
        add_err: Mutex<Option<&'static str>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl CommandRunner for RouteScriptRunner {
        fn run(&self, _program: &str, args: &[&str]) -> Result<String> {
            self.calls
                .lock()
                .expect("calls")
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            if args.len() >= 2 && args[1] == "get" {
                return (self.lookup_reply)(args);
            }
            if args.len() >= 2
                && args[1] == "add"
                && let Some(msg) = self.add_err.lock().expect("add_err").take()
            {
                bail!("{msg}");
            }
            Ok(String::new())
        }
    }

    fn test_config(vlans: Vec<ProjectedVirtualLan>) -> ClientConfig {
        let ep = Endpoint {
            id: "ep-hy2".into(),
            name: "hy2".into(),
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
                upstream: "1.1.1.1:53".into(),
                bootstrap_upstream: None,
                cache_entries: 64,
            },
            server: None,
            endpoints: vec![ep],
            selected: "ep-hy2".into(),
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
            ingress: Some(xp_client::config::ClientIngressConfig::default()),
            routing: xp_client::routing::RoutingConfig::default(),
        }
    }

    fn sample_vlan(
        id: &str,
        v4_cidr: Option<&str>,
        v6_cidr: Option<&str>,
        remote: &[&str],
    ) -> ProjectedVirtualLan {
        ProjectedVirtualLan {
            cluster_id: "c1".into(),
            user_id: "u1".into(),
            vlan_id: id.into(),
            name: id.into(),
            virtual_ipv4_cidr: v4_cidr.map(str::to_owned),
            virtual_ipv6_cidr: v6_cidr.map(str::to_owned),
            peer_id: "p1".into(),
            virtual_ipv4: v4_cidr.map(|c| {
                let net: Ipv4Net = c.parse().unwrap();
                Ipv4Addr::from(u32::from(net.network()) + 2).to_string()
            }),
            virtual_ipv6: v6_cidr.map(|c| {
                let net: Ipv6Net = c.parse().unwrap();
                Ipv6Addr::from(u128::from(net.network()) + 2).to_string()
            }),
            hub_node_id: "node-1".into(),
            hub_endpoint_ids: vec!["ep-hy2".into()],
            exported_subnets: Vec::new(),
            remote_subnets: remote
                .iter()
                .map(|cidr| ProjectedRemoteSubnet {
                    cidr: (*cidr).to_owned(),
                    label: None,
                    peer_id: "p2".into(),
                })
                .collect(),
            payload_mtu: 1380,
        }
    }

    #[test]
    fn delete_owned_vlan_route_enforces_exact_interface_and_mask_for_v4_and_v6() {
        let runner = RouteScriptRunner {
            lookup_reply: Box::new(|args| match args {
                ["-n", "get", "-net", "192.168.31.0/24"] => Ok(
                    "destination: 192.168.31.0\nmask: 255.255.255.0\ninterface: utun10\n".into(),
                ),
                ["-n", "get", "-net", "10.20.0.0/16"] => {
                    Ok("destination: 10.20.0.0\nmask: 255.255.0.0\ninterface: utun99\n".into())
                }
                ["-n", "get", "-net", "10.30.0.0/16"] => {
                    Ok("destination: 10.30.0.0\nmask: 255.255.255.0\ninterface: utun10\n".into())
                }
                ["-n", "get", "-inet6", "-net", "fd00:10::/64"] => Ok(
                    "destination: fd00:10::%utun10\nmask: ffff:ffff:ffff:ffff::\n\
                        interface: utun10\n"
                        .into(),
                ),
                _ => bail!("not found"),
            }),
            add_err: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        };

        assert!(delete_owned_vlan_route(
            &runner,
            "192.168.31.0/24".parse().unwrap(),
            "utun10"
        ));
        assert!(!delete_owned_vlan_route(
            &runner,
            "10.20.0.0/16".parse().unwrap(),
            "utun10"
        ));
        assert!(!delete_owned_vlan_route(
            &runner,
            "10.30.0.0/16".parse().unwrap(),
            "utun10"
        ));
        assert!(delete_owned_vlan_route(
            &runner,
            "fd00:10::/64".parse().unwrap(),
            "utun10"
        ));

        let calls = runner.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c
            == &[
                "-n",
                "delete",
                "-net",
                "192.168.31.0/24",
                "-interface",
                "utun10"
            ]));
        assert!(calls.iter().any(|c| {
            c == &[
                "-n",
                "delete",
                "-inet6",
                "-net",
                "fd00:10::/64",
                "-interface",
                "utun10",
            ]
        }));
        assert!(
            !calls.iter().any(|c| {
                c.get(1).map(String::as_str) == Some("delete")
                    && c.iter().any(|s| s == "10.20.0.0/16" || s == "10.30.0.0/16")
            }),
            "must never delete foreign or mask-mismatched routes: {calls:?}"
        );
    }

    #[test]
    fn sync_vlan_routes_is_diff_only_and_rolls_back_partial_add_failure() {
        let runner = RouteScriptRunner {
            lookup_reply: Box::new(|args| match args {
                ["-n", "get", "-net", cidr] => {
                    let net: IpNet = cidr.parse().unwrap();
                    Ok(format!(
                        "destination: {}\nmask: {}\ninterface: utun11\n",
                        net.network(),
                        net.netmask()
                    ))
                }
                _ => bail!("missing"),
            }),
            add_err: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        };
        let cur = vec![
            "192.168.10.0/24".parse().unwrap(),
            "192.168.20.0/24".parse().unwrap(),
        ];
        let des = vec![
            "192.168.20.0/24".parse().unwrap(),
            "192.168.30.0/24".parse().unwrap(),
        ];
        let synced = sync_vlan_routes(&runner, "utun11", &cur, &des, None).unwrap();
        assert_eq!(synced, des);
        let calls = runner.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c
            == &[
                "-n",
                "delete",
                "-net",
                "192.168.10.0/24",
                "-interface",
                "utun11"
            ]));
        assert!(calls.iter().any(|c| c
            == &[
                "-n",
                "add",
                "-net",
                "192.168.30.0/24",
                "-interface",
                "utun11"
            ]));
        assert!(
            !calls
                .iter()
                .any(|c| c.iter().any(|s| s == "192.168.20.0/24"))
        );
        drop(calls);

        // Fail second add and confirm rollback deletes the newly added first route.
        let fail_runner = RouteScriptRunner {
            lookup_reply: Box::new(|args| match args {
                ["-n", "get", "-net", "192.168.40.0/24"] => Ok(
                    "destination: 192.168.40.0\nmask: 255.255.255.0\ninterface: utun11\n".into(),
                ),
                _ => bail!("not found"),
            }),
            add_err: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        };
        struct SecondAddFail(RouteScriptRunner, Mutex<usize>);
        impl CommandRunner for SecondAddFail {
            fn run(&self, program: &str, args: &[&str]) -> Result<String> {
                if args.len() >= 2 && args[1] == "add" {
                    let mut n = self.1.lock().unwrap();
                    *n += 1;
                    if *n == 2 {
                        bail!("simulated route add error");
                    }
                }
                self.0.run(program, args)
            }
        }
        let fail2 = SecondAddFail(fail_runner, Mutex::new(0));
        let err = sync_vlan_routes(
            &fail2,
            "utun11",
            &[],
            &[
                "192.168.40.0/24".parse().unwrap(),
                "192.168.50.0/24".parse().unwrap(),
            ],
            None,
        )
        .expect_err("second add must fail");
        assert!(format!("{err:#}").contains("simulated route add error"));
        let calls2 = fail2.0.calls.lock().unwrap();
        assert!(calls2.iter().any(|c| c
            == &[
                "-n",
                "delete",
                "-net",
                "192.168.40.0/24",
                "-interface",
                "utun11"
            ]));
    }

    #[test]
    fn mount_plan_handles_local_overlap_global_tun_and_cross_vlan_conflicts() {
        let mut cfg = test_config(vec![
            sample_vlan(
                "vlan-a",
                Some("10.0.0.0/24"),
                Some("fd00:10::/64"),
                &["192.168.31.0/24", "172.16.0.0/16", "10.90.0.0/24"],
            ),
            sample_vlan("vlan-b", Some("100.64.20.0/24"), None, &["10.90.0.0/25"]),
        ]);
        cfg.vlan_mounts.insert(
            "vlan-a".into(),
            VlanMountPrefs {
                enabled: true,
                mounted_subnets: [
                    ("192.168.31.0/24".into(), true),
                    ("172.16.0.0/16".into(), true),
                    ("10.90.0.0/24".into(), true),
                ]
                .into_iter()
                .collect(),
            },
        );
        cfg.vlan_mounts.insert(
            "vlan-b".into(),
            VlanMountPrefs {
                enabled: true,
                mounted_subnets: [("10.90.0.0/25".into(), true)].into_iter().collect(),
            },
        );

        let physical = vec![
            "192.168.31.0/24".parse().unwrap(),
            "172.16.5.0/24".parse().unwrap(), // subnet inside 172.16.0.0/16 -> overlap!
        ];
        let plan = compute_vlan_mount_plan(&cfg, &[], &physical, true);

        // `10.0.0.0/24` overlaps global TUN `10.0.0.0/30` (supernet); suspended but kept in bypass.
        assert_eq!(
            plan.subnet_states[&("vlan-a".into(), "10.0.0.0/24".into())],
            VlanSubnetHostState::SuspendedLocalOverlap
        );
        assert_eq!(
            plan.subnet_states[&("vlan-a".into(), "192.168.31.0/24".into())],
            VlanSubnetHostState::SuspendedLocalOverlap
        );
        assert_eq!(
            plan.subnet_states[&("vlan-a".into(), "172.16.0.0/16".into())],
            VlanSubnetHostState::SuspendedLocalOverlap
        );
        assert_eq!(
            plan.subnet_states[&("vlan-a".into(), "fd00:10::/64".into())],
            VlanSubnetHostState::Mounted
        );
        assert_eq!(
            plan.subnet_states[&("vlan-a".into(), "10.90.0.0/24".into())],
            VlanSubnetHostState::Mounted
        );
        assert_eq!(
            plan.subnet_states[&("vlan-b".into(), "10.90.0.0/25".into())],
            VlanSubnetHostState::CrossVlanConflict
        );
        assert_eq!(
            plan.per_vlan_routes["vlan-a"],
            vec!["10.90.0.0/24", "fd00:10::/64"]
        );
        assert_eq!(plan.per_vlan_routes["vlan-b"], vec!["100.64.20.0/24"]);
        // Suspended CIDRs stay in priority_cidrs and extra_bypass_domains.
        for expected in [
            "10.0.0.0/24",
            "10.90.0.0/24",
            "100.64.20.0/24",
            "172.16.0.0/16",
            "192.168.31.0/24",
            "fd00:10::/64",
        ] {
            assert!(
                plan.extra_bypass_domains.iter().any(|d| d == expected),
                "missing bypass {expected}"
            );
        }
        assert!(
            !plan
                .extra_bypass_domains
                .iter()
                .any(|d| d == "10.90.0.0/25")
        );

        // When global TUN is inactive, `10.0.0.0/24` resumes mounting automatically.
        let no_tun_plan = compute_vlan_mount_plan(&cfg, &[], &physical, false);
        assert_eq!(
            no_tun_plan.subnet_states[&("vlan-a".into(), "10.0.0.0/24".into())],
            VlanSubnetHostState::Mounted
        );
    }
}
