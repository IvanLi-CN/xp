//! OS-level macOS `utun` allocation and route/DNS operations for `tun_helper`.

use super::{
    DARWIN_TUN_IPV4_ROUTES, DEFAULT_DNS_SNAPSHOT_PATH, LEGACY_SPLIT_ROUTE, RouteDnsOps,
    TUN_LOCAL_ADDR, TUN_NETMASK, TUN_PEER_ADDR, UtunAllocator,
};
use crate::macos_dns::{ScDynamicStoreDnsRegistrar, TemporaryDnsRegistrar};
use crate::system_proxy::CommandRunner;
use crate::vlan_route::{
    VlanInterfaceConfig, apply_vlan_interface_and_routes, rollback_vlan_routes,
    sync_vlan_routes as sync_os_vlan_routes,
};
use anyhow::{Context, Result, bail};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

/// Production macOS kernel `utun` allocator using `PF_SYSTEM` / `SYSPROTO_CONTROL`.
#[cfg(target_os = "macos")]
#[derive(Default)]
pub struct MacosKernelUtunAllocator;

#[cfg(target_os = "macos")]
impl UtunAllocator for MacosKernelUtunAllocator {
    fn allocate(&self, _mtu: u16) -> Result<(OwnedFd, String)> {
        use std::os::fd::FromRawFd;

        const PF_SYSTEM: i32 = 32;
        const SYSPROTO_CONTROL: i32 = 2;
        const AF_SYS_CONTROL: u16 = 2;
        const CTLIOCGINFO: libc::c_ulong = 0xc064_4e03;
        const UTUN_OPT_IFNAME: i32 = 2;
        const UTUN_CONTROL_NAME: &[u8] = b"com.apple.net.utun_control\0";

        #[repr(C)]
        struct CtlInfo {
            ctl_id: u32,
            ctl_name: [u8; 96],
        }
        #[repr(C)]
        struct SockaddrCtl {
            sc_len: u8,
            sc_family: u8,
            ss_sysaddr: u16,
            sc_id: u32,
            sc_unit: u32,
            sc_reserved: [u32; 5],
        }

        // Safety: opens a kernel control socket for macOS utun allocation.
        let raw = unsafe { libc::socket(PF_SYSTEM, libc::SOCK_DGRAM, SYSPROTO_CONTROL) };
        if raw < 0 {
            return Err(io::Error::last_os_error()).context("open PF_SYSTEM socket");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut info = CtlInfo {
            ctl_id: 0,
            ctl_name: [0u8; 96],
        };
        info.ctl_name[..UTUN_CONTROL_NAME.len()].copy_from_slice(UTUN_CONTROL_NAME);
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), CTLIOCGINFO, &mut info) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("CTLIOCGINFO utun_control");
        }
        let addr = SockaddrCtl {
            sc_len: std::mem::size_of::<SockaddrCtl>() as u8,
            sc_family: PF_SYSTEM as u8,
            ss_sysaddr: AF_SYS_CONTROL,
            sc_id: info.ctl_id,
            sc_unit: 0,
            sc_reserved: [0; 5],
        };
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&addr as *const SockaddrCtl).cast(),
                std::mem::size_of::<SockaddrCtl>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("connect utun control socket");
        }
        let mut name_buf = [0u8; 32];
        let mut name_len = name_buf.len() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                SYSPROTO_CONTROL,
                UTUN_OPT_IFNAME,
                name_buf.as_mut_ptr().cast(),
                &mut name_len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("getsockopt UTUN_OPT_IFNAME");
        }
        let len = name_buf
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(name_len as usize);
        let name = String::from_utf8_lossy(&name_buf[..len]).into_owned();
        Ok((fd, name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsServiceSnapshot {
    pub service: String,
    pub servers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunDnsSnapshot {
    pub services: Vec<DnsServiceSnapshot>,
}

/// Parses `networksetup -getdnsservers <service>` output into saved servers (empty = DHCP).
pub fn parse_dns_servers(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("There aren't any DNS Servers"))
        .map(str::to_owned)
        .collect()
}

/// Production macOS route/DNS controller backed by `ifconfig`, `route`, and `SCDynamicStore`.
pub struct OsRouteDnsOps {
    runner: Arc<dyn CommandRunner>,
    snapshot_path: std::path::PathBuf,
    dns_registrar: Arc<dyn TemporaryDnsRegistrar>,
    active_dns_lease: Mutex<Option<Box<dyn Send>>>,
}

impl OsRouteDnsOps {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self::with_snapshot_path(runner, std::path::PathBuf::from(DEFAULT_DNS_SNAPSHOT_PATH))
    }

    pub fn with_snapshot_path(
        runner: Arc<dyn CommandRunner>,
        snapshot_path: std::path::PathBuf,
    ) -> Self {
        Self::with_registrar(runner, snapshot_path, Arc::new(ScDynamicStoreDnsRegistrar))
    }

    pub fn with_registrar(
        runner: Arc<dyn CommandRunner>,
        snapshot_path: std::path::PathBuf,
        dns_registrar: Arc<dyn TemporaryDnsRegistrar>,
    ) -> Self {
        Self {
            runner,
            snapshot_path,
            dns_registrar,
            active_dns_lease: Mutex::new(None),
        }
    }

    fn flush_dns_cache(&self) {
        let _ = self.runner.run("/usr/bin/dscacheutil", &["-flushcache"]);
        let _ = self
            .runner
            .run("/usr/bin/killall", &["-HUP", "mDNSResponder"]);
    }
}

fn delete_owned_split_route(
    runner: &dyn CommandRunner,
    cidr: &str,
    own_utun: Option<&str>,
) -> bool {
    let Ok(out) = runner.run("/sbin/route", &["-n", "get", "-net", cidr]) else {
        return false;
    };
    let Some(entry) = crate::net_route::parse_route_entry(&out) else {
        return false;
    };
    let expected_net = cidr.split('/').next().unwrap_or(cidr);
    if entry
        .destination
        .as_deref()
        .is_some_and(|dest| dest != expected_net)
    {
        return false;
    }
    let own_peer: IpAddr = TUN_PEER_ADDR.parse().expect("valid peer");
    let matches_iface = own_utun
        .filter(|s| !s.is_empty())
        .is_some_and(|s| s == entry.interface);
    if entry.gateway != Some(own_peer) && !matches_iface {
        return false;
    }
    runner
        .run(
            "/sbin/route",
            &["-n", "delete", "-net", cidr, TUN_PEER_ADDR],
        )
        .is_ok()
}

impl RouteDnsOps for OsRouteDnsOps {
    fn preflight(&self, own_utuns: &[String]) -> Result<()> {
        let own_peer: IpAddr = TUN_PEER_ADDR.parse().expect("valid peer");
        if let Some((iface, gateway)) =
            crate::net_route::detect_foreign_tun_route(self.runner.as_ref(), own_utuns, own_peer)?
        {
            let gw = gateway.map(|ip| format!(" -> {ip}")).unwrap_or_default();
            bail!(
                "检测到其他 TUN 虚拟网卡正在接管系统路由（{iface}{gw}），\
                 请先关闭其他 VPN/代理的 TUN 模式后再开启 XP TUN"
            );
        }
        Ok(())
    }

    fn apply(
        &self,
        utun_name: &str,
        mtu: u16,
        _bypass_ips: &[IpAddr],
        own_utuns: &[String],
    ) -> Result<()> {
        let own_peer: IpAddr = TUN_PEER_ADDR.parse().expect("valid peer");
        let mut excluded = own_utuns.to_vec();
        if !excluded.iter().any(|name| name == utun_name) {
            excluded.push(utun_name.to_owned());
        }
        if let Some((iface, gateway)) =
            crate::net_route::detect_foreign_tun_route(self.runner.as_ref(), &excluded, own_peer)?
        {
            let gw = gateway.map(|ip| format!(" -> {ip}")).unwrap_or_default();
            bail!(
                "检测到其他 TUN 虚拟网卡正在接管系统路由（{iface}{gw}），\
                 请先关闭其他 VPN/代理的 TUN 模式后再开启 XP TUN"
            );
        }

        let mtu_s = mtu.to_string();
        self.runner.run(
            "/sbin/ifconfig",
            &[
                utun_name,
                "inet",
                TUN_LOCAL_ADDR,
                TUN_PEER_ADDR,
                "netmask",
                TUN_NETMASK,
                "mtu",
                &mtu_s,
                "up",
            ],
        )?;
        let _ =
            delete_owned_split_route(self.runner.as_ref(), LEGACY_SPLIT_ROUTE.0, Some(utun_name));
        for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
            let _ = delete_owned_split_route(self.runner.as_ref(), cidr, Some(utun_name));
        }
        // Install Darwin-safe non-zero-key sub-ranges (never 0.0.0.0/1) so IP_BOUND_IF
        // scoped lookups continue matching 0.0.0.0/0 on the physical uplink interface.
        for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
            self.runner
                .run("/sbin/route", &["-n", "add", "-net", cidr, TUN_PEER_ADDR])?;
        }
        // Register an unscoped temporary catch-all resolver so mDNSResponder routes DNS
        // through utun instead of scoping queries to Wi-Fi (en0).
        let lease = self.dns_registrar.register(utun_name, &[TUN_PEER_ADDR])?;
        *self.active_dns_lease.lock().expect("dns_lease") = Some(lease);
        self.flush_dns_cache();
        Ok(())
    }

    fn rollback(&self, utun_name: &str) -> Result<()> {
        let had_lease = self
            .active_dns_lease
            .lock()
            .expect("dns_lease")
            .take()
            .is_some();
        let own = (!utun_name.is_empty()).then_some(utun_name);
        let mut del_any = delete_owned_split_route(self.runner.as_ref(), LEGACY_SPLIT_ROUTE.0, own);
        for &(cidr, _) in DARWIN_TUN_IPV4_ROUTES {
            del_any |= delete_owned_split_route(self.runner.as_ref(), cidr, own);
        }
        let had_snapshot = self.snapshot_path.exists();
        if had_snapshot {
            let raw = std::fs::read_to_string(&self.snapshot_path)?;
            let snapshot: TunDnsSnapshot =
                serde_json::from_str(&raw).context("parse dns snapshot")?;
            for svc in &snapshot.services {
                if svc.servers.is_empty() {
                    let _ = self.runner.run(
                        "/usr/sbin/networksetup",
                        &["-setdnsservers", &svc.service, "Empty"],
                    );
                } else {
                    let mut args = vec!["-setdnsservers", svc.service.as_str()];
                    args.extend(svc.servers.iter().map(String::as_str));
                    let _ = self.runner.run("/usr/sbin/networksetup", &args);
                }
            }
            match std::fs::remove_file(&self.snapshot_path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).context("remove dns snapshot"),
            }
        }
        if had_lease || had_snapshot || del_any {
            self.flush_dns_cache();
        }
        Ok(())
    }

    fn apply_vlan(
        &self,
        utun_name: &str,
        cfg: &VlanInterfaceConfig,
        routes: &[IpNet],
    ) -> Result<()> {
        apply_vlan_interface_and_routes(self.runner.as_ref(), utun_name, cfg, routes)
    }

    fn sync_vlan_routes(
        &self,
        utun_name: &str,
        current: &[IpNet],
        desired: &[IpNet],
        virtual_ipv6_net: Option<IpNet>,
    ) -> Result<Vec<IpNet>> {
        sync_os_vlan_routes(
            self.runner.as_ref(),
            utun_name,
            current,
            desired,
            virtual_ipv6_net,
        )
    }

    fn rollback_vlan(&self, utun_name: &str, owned: &[IpNet]) -> Result<()> {
        rollback_vlan_routes(self.runner.as_ref(), utun_name, owned);
        Ok(())
    }

    fn recover_stale(&self) -> Result<()> {
        self.rollback("")
    }
}
