//! Minimal macOS Privileged TUN Helper protocol, server, and client (ADR 0057).
//!
//! Only creates `utun`, configures routes/DNS, transfers the `utun` fd to an authorized
//! unprivileged peer via `SCM_RIGHTS`, and rolls back deterministically on disconnect.
//! Zero packets ever cross the control socket and zero arbitrary commands are accepted.

use crate::scm_rights::{recv_json_with_optional_fd, send_json_with_optional_fd, verify_peer_uid};
use crate::system_proxy::CommandRunner;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;

pub const DEFAULT_HELPER_SOCKET: &str = "/var/run/xp-tun-helper.sock";
pub const DEFAULT_DNS_SNAPSHOT_PATH: &str = "/var/run/xp-tun-helper.dns-snapshot.json";
const TUN_LOCAL_ADDR: &str = "10.0.0.2";
const TUN_PEER_ADDR: &str = "10.0.0.1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HelperRequest {
    OpenTun {
        mtu: u16,
        #[serde(default)]
        bypass_ips: Vec<IpAddr>,
    },
    Status,
    CloseTun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HelperResponse {
    Opened {
        utun_name: String,
        mtu: u16,
    },
    Status {
        active: bool,
        utun_name: Option<String>,
    },
    Closed,
    Error {
        code: String,
        message: String,
    },
}

/// Allocates a `utun` descriptor (real kernel `PF_SYSTEM` socket or test socketpair).
pub trait UtunAllocator: Send + Sync + 'static {
    fn allocate(&self, mtu: u16) -> Result<(OwnedFd, String)>;
}

/// Applies and deterministically rolls back split routes and DNS for the active `utun`.
pub trait RouteDnsOps: Send + Sync + 'static {
    /// Checks host routing prerequisites before allocating a `utun` descriptor.
    fn preflight(&self) -> Result<()> {
        Ok(())
    }
    fn apply(&self, utun_name: &str, mtu: u16, bypass_ips: &[IpAddr]) -> Result<()>;
    fn rollback(&self, utun_name: &str) -> Result<()>;
    /// Recovers leftover route/DNS state persisted by a previously crashed helper process.
    fn recover_stale(&self) -> Result<()> {
        Ok(())
    }
}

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

/// Production macOS route/DNS controller backed by `ifconfig`, `route`, and `networksetup`.
pub struct OsRouteDnsOps {
    runner: Arc<dyn CommandRunner>,
    snapshot_path: std::path::PathBuf,
}

impl OsRouteDnsOps {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self::with_snapshot_path(runner, std::path::PathBuf::from(DEFAULT_DNS_SNAPSHOT_PATH))
    }

    pub fn with_snapshot_path(
        runner: Arc<dyn CommandRunner>,
        snapshot_path: std::path::PathBuf,
    ) -> Self {
        Self {
            runner,
            snapshot_path,
        }
    }

    fn capture_dns_snapshot(&self) -> Result<TunDnsSnapshot> {
        let mut services = Vec::new();
        for service in crate::system_proxy::resolve_target_services(self.runner.as_ref())? {
            let raw_dns = self
                .runner
                .run("/usr/sbin/networksetup", &["-getdnsservers", &service])?;
            services.push(DnsServiceSnapshot {
                service,
                servers: parse_dns_servers(&raw_dns),
            });
        }
        Ok(TunDnsSnapshot { services })
    }

    fn save_dns_snapshot(&self, snapshot: &TunDnsSnapshot) -> Result<()> {
        use std::io::Write;
        let dir = self
            .snapshot_path
            .parent()
            .context("dns snapshot path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".xp-tun-dns.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec_pretty(snapshot)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.snapshot_path)?;
        Ok(())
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
    probe_ip: &str,
    cidr: &str,
    own_utun: Option<&str>,
) -> bool {
    let Ok(out) = runner.run("/sbin/route", &["-n", "get", probe_ip]) else {
        return false;
    };
    let Some((iface, gateway)) = crate::net_route::parse_route_lookup(&out) else {
        return false;
    };
    let own_peer: IpAddr = TUN_PEER_ADDR.parse().expect("valid peer");
    let matches_iface = own_utun
        .filter(|s| !s.is_empty())
        .is_some_and(|s| s == iface);
    if gateway != Some(own_peer) && !matches_iface {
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
    fn preflight(&self) -> Result<()> {
        let own_peer: IpAddr = TUN_PEER_ADDR.parse().expect("valid peer");
        if let Some((iface, gateway)) =
            crate::net_route::detect_foreign_tun_route(self.runner.as_ref(), None, own_peer)?
        {
            let gw = gateway.map(|ip| format!(" -> {ip}")).unwrap_or_default();
            bail!(
                "检测到其他 TUN 虚拟网卡正在接管系统路由（{iface}{gw}），\
                 请先关闭其他 VPN/代理的 TUN 模式后再开启 XP TUN"
            );
        }
        Ok(())
    }

    fn apply(&self, utun_name: &str, mtu: u16, _bypass_ips: &[IpAddr]) -> Result<()> {
        let own_peer: IpAddr = TUN_PEER_ADDR.parse().expect("valid peer");
        if let Some((iface, gateway)) = crate::net_route::detect_foreign_tun_route(
            self.runner.as_ref(),
            Some(utun_name),
            own_peer,
        )? {
            let gw = gateway.map(|ip| format!(" -> {ip}")).unwrap_or_default();
            bail!(
                "检测到其他 TUN 虚拟网卡正在接管系统路由（{iface}{gw}），\
                 请先关闭其他 VPN/代理的 TUN 模式后再开启 XP TUN"
            );
        }

        let snapshot = if self.snapshot_path.exists() {
            let raw = std::fs::read_to_string(&self.snapshot_path)?;
            serde_json::from_str::<TunDnsSnapshot>(&raw).context("parse dns snapshot")?
        } else {
            let captured = self.capture_dns_snapshot()?;
            self.save_dns_snapshot(&captured)?;
            captured
        };

        let mtu_s = mtu.to_string();
        self.runner.run(
            "/sbin/ifconfig",
            &[
                utun_name,
                "inet",
                TUN_LOCAL_ADDR,
                TUN_PEER_ADDR,
                "mtu",
                &mtu_s,
                "up",
            ],
        )?;
        let _ = delete_owned_split_route(
            self.runner.as_ref(),
            "1.1.1.1",
            "0.0.0.0/1",
            Some(utun_name),
        );
        let _ = delete_owned_split_route(
            self.runner.as_ref(),
            "128.0.0.1",
            "128.0.0.0/1",
            Some(utun_name),
        );
        self.runner.run(
            "/sbin/route",
            &["-n", "add", "-net", "0.0.0.0/1", TUN_PEER_ADDR],
        )?;
        self.runner.run(
            "/sbin/route",
            &["-n", "add", "-net", "128.0.0.0/1", TUN_PEER_ADDR],
        )?;
        // Outbound sockets are protected with IP_BOUND_IF/IPV6_BOUND_IF; never add lo0
        // host routes for server IPs or node reachability breaks.
        for svc in &snapshot.services {
            self.runner.run(
                "/usr/sbin/networksetup",
                &["-setdnsservers", &svc.service, TUN_PEER_ADDR],
            )?;
        }
        self.flush_dns_cache();
        Ok(())
    }

    fn rollback(&self, utun_name: &str) -> Result<()> {
        let own = (!utun_name.is_empty()).then_some(utun_name);
        let del_low = delete_owned_split_route(self.runner.as_ref(), "1.1.1.1", "0.0.0.0/1", own);
        let del_high =
            delete_owned_split_route(self.runner.as_ref(), "128.0.0.1", "128.0.0.0/1", own);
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
        if had_snapshot || del_low || del_high {
            self.flush_dns_cache();
        }
        Ok(())
    }

    fn recover_stale(&self) -> Result<()> {
        if self.snapshot_path.exists() {
            self.rollback("")?;
        }
        Ok(())
    }
}

struct RollbackGuard {
    utun_name: Option<String>,
    ops: Arc<dyn RouteDnsOps>,
}

impl Drop for RollbackGuard {
    fn drop(&mut self) {
        if let Some(name) = self.utun_name.take() {
            let _ = self.ops.rollback(&name);
        }
    }
}

/// Serves one authorized helper connection until `CloseTun` or abrupt peer EOF.
pub fn handle_helper_connection(
    stream: UnixStream,
    allowed_uid: u32,
    allocator: Arc<dyn UtunAllocator>,
    route_ops: Arc<dyn RouteDnsOps>,
) -> Result<()> {
    let raw_fd = stream.as_raw_fd();
    if let Err(err) = verify_peer_uid(raw_fd, allowed_uid) {
        let resp = HelperResponse::Error {
            code: "unauthorized_peer".to_owned(),
            message: err.to_string(),
        };
        let _ = send_response(raw_fd, &resp, None);
        return Err(err.into());
    }

    let mut guard = RollbackGuard {
        utun_name: None,
        ops: Arc::clone(&route_ops),
    };
    loop {
        let (bytes, _) = match recv_json_with_optional_fd(raw_fd) {
            Ok(frame) => frame,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                // Control socket closed abruptly (e.g. main process SIGKILL): Drop rolls back.
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        };
        let req: HelperRequest = match serde_json::from_slice(&bytes) {
            Ok(req) => req,
            Err(err) => {
                let resp = HelperResponse::Error {
                    code: "bad_request".to_owned(),
                    message: err.to_string(),
                };
                send_response(raw_fd, &resp, None)?;
                continue;
            }
        };
        match req {
            HelperRequest::OpenTun { mtu, bypass_ips } => {
                if guard.utun_name.is_some() {
                    let resp = HelperResponse::Error {
                        code: "already_open".to_owned(),
                        message: "a utun session is already active".to_owned(),
                    };
                    send_response(raw_fd, &resp, None)?;
                    continue;
                }
                if let Err(err) = route_ops.preflight() {
                    let resp = HelperResponse::Error {
                        code: "route_apply_failed".to_owned(),
                        message: format!("{err:#}"),
                    };
                    send_response(raw_fd, &resp, None)?;
                    continue;
                }
                let (utun_fd, utun_name) = allocator.allocate(mtu)?;
                if let Err(err) = route_ops.apply(&utun_name, mtu, &bypass_ips) {
                    let _ = route_ops.rollback(&utun_name);
                    let resp = HelperResponse::Error {
                        code: "route_apply_failed".to_owned(),
                        message: format!("{err:#}"),
                    };
                    send_response(raw_fd, &resp, None)?;
                    continue;
                }
                guard.utun_name = Some(utun_name.clone());
                let resp = HelperResponse::Opened { utun_name, mtu };
                send_response(raw_fd, &resp, Some(utun_fd.as_raw_fd()))?;
            }
            HelperRequest::Status => {
                let resp = HelperResponse::Status {
                    active: guard.utun_name.is_some(),
                    utun_name: guard.utun_name.clone(),
                };
                send_response(raw_fd, &resp, None)?;
            }
            HelperRequest::CloseTun => {
                if let Some(name) = guard.utun_name.take() {
                    let _ = route_ops.rollback(&name);
                }
                send_response(raw_fd, &HelperResponse::Closed, None)?;
                return Ok(());
            }
        }
    }
}

fn send_response(raw_fd: i32, resp: &HelperResponse, fd: Option<i32>) -> Result<()> {
    let encoded = serde_json::to_vec(resp)?;
    send_json_with_optional_fd(raw_fd, &encoded, fd)?;
    Ok(())
}

/// Binds and serves the helper Unix domain socket synchronously.
pub fn run_helper_server(
    socket_path: &Path,
    allowed_uid: u32,
    allocator: Arc<dyn UtunAllocator>,
    route_ops: Arc<dyn RouteDnsOps>,
) -> Result<()> {
    let _ = route_ops.recover_stale();
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("bind helper socket {}", socket_path.display()))?;
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let is_root = unsafe { libc::geteuid() == 0 };
        if is_root && let Ok(c_path) = CString::new(socket_path.as_os_str().as_bytes()) {
            // Restrict socket strictly to allowed_uid when running as root daemon.
            unsafe {
                libc::chown(c_path.as_ptr(), allowed_uid, u32::MAX);
            }
            std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
        } else {
            std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = handle_helper_connection(
            stream,
            allowed_uid,
            Arc::clone(&allocator),
            Arc::clone(&route_ops),
        );
    }
    Ok(())
}

/// Unprivileged client handle keeping the helper control stream alive while TUN is open.
#[derive(Debug)]
pub struct TunHelperClient {
    stream: UnixStream,
    utun_name: String,
}

impl TunHelperClient {
    /// Connects to the helper socket, requests `utun`, and returns the `SCM_RIGHTS` descriptor.
    pub fn open(socket_path: &Path, mtu: u16, bypass_ips: Vec<IpAddr>) -> Result<(Self, OwnedFd)> {
        let stream = UnixStream::connect(socket_path)
            .with_context(|| format!("connect helper socket {}", socket_path.display()))?;
        let req = HelperRequest::OpenTun { mtu, bypass_ips };
        let encoded = serde_json::to_vec(&req)?;
        send_json_with_optional_fd(stream.as_raw_fd(), &encoded, None)?;
        let (bytes, maybe_fd) = recv_json_with_optional_fd(stream.as_raw_fd())?;
        let resp: HelperResponse = serde_json::from_slice(&bytes)?;
        match (resp, maybe_fd) {
            (HelperResponse::Opened { utun_name, .. }, Some(fd)) => {
                Ok((Self { stream, utun_name }, fd))
            }
            (HelperResponse::Error { code, message }, _) => {
                bail!("helper error ({code}): {message}")
            }
            _ => bail!("helper returned Opened without SCM_RIGHTS utun descriptor"),
        }
    }

    pub fn utun_name(&self) -> &str {
        &self.utun_name
    }

    /// Queries the helper daemon without allocating a `utun` descriptor.
    pub fn status(socket_path: &Path) -> Result<(bool, Option<String>)> {
        let stream = UnixStream::connect(socket_path)
            .with_context(|| format!("connect helper socket {}", socket_path.display()))?;
        let encoded = serde_json::to_vec(&HelperRequest::Status)?;
        send_json_with_optional_fd(stream.as_raw_fd(), &encoded, None)?;
        let (bytes, _) = recv_json_with_optional_fd(stream.as_raw_fd())?;
        let resp: HelperResponse = serde_json::from_slice(&bytes)?;
        match resp {
            HelperResponse::Status { active, utun_name } => Ok((active, utun_name)),
            HelperResponse::Error { code, message } => {
                bail!("helper error ({code}): {message}")
            }
            other => bail!("unexpected helper status response: {other:?}"),
        }
    }

    /// Requests graceful teardown and route/DNS rollback.
    pub fn close(self) -> Result<()> {
        let encoded = serde_json::to_vec(&HelperRequest::CloseTun)?;
        send_json_with_optional_fd(self.stream.as_raw_fd(), &encoded, None)?;
        let (bytes, _) = recv_json_with_optional_fd(self.stream.as_raw_fd())?;
        let _resp: HelperResponse = serde_json::from_slice(&bytes)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "tun_helper_tests.rs"]
mod tests;
