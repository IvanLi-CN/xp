//! Minimal macOS Privileged TUN Helper protocol, server, and client (ADR 0057).
//!
//! Only creates `utun`, configures routes/DNS, transfers the `utun` fd to an authorized
//! unprivileged peer via `SCM_RIGHTS`, and rolls back deterministically on disconnect.
//! Zero packets ever cross the control socket and zero arbitrary commands are accepted.

use crate::scm_rights::{recv_json_with_optional_fd, send_json_with_optional_fd, verify_peer_uid};
use crate::vlan_route::{VlanInterfaceConfig, parse_and_normalize_routes};
use anyhow::{Context, Result, bail};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[path = "tun_helper_os.rs"]
mod os;

#[cfg(target_os = "macos")]
pub use os::MacosKernelUtunAllocator;
pub use os::{DnsServiceSnapshot, OsRouteDnsOps, TunDnsSnapshot, parse_dns_servers};

const PROXY_SESSION_KEY: &str = "proxy";

pub const DEFAULT_HELPER_SOCKET: &str = "/var/run/xp-tun-helper.sock";
pub const DEFAULT_DNS_SNAPSHOT_PATH: &str = "/var/run/xp-tun-helper.dns-snapshot.json";
const TUN_LOCAL_ADDR: &str = "10.0.0.2";
const TUN_PEER_ADDR: &str = "10.0.0.1";
const TUN_NETMASK: &str = "255.255.255.252";
/// Non-zero-key IPv4 sub-ranges covering `1.0.0.0`..`255.255.255.255`.
///
/// Using `0.0.0.0/1` collides with `0.0.0.0/0` in Darwin's IPv4 radix tree and breaks
/// `IP_BOUND_IF` scoped lookups with `ENETUNREACH` (os error 51).
pub const DARWIN_TUN_IPV4_ROUTES: &[(&str, &str)] = &[
    ("1.0.0.0/8", "1.1.1.1"),
    ("2.0.0.0/7", "2.0.0.1"),
    ("4.0.0.0/6", "4.0.0.1"),
    ("8.0.0.0/5", "8.8.8.8"),
    ("16.0.0.0/4", "16.0.0.1"),
    ("32.0.0.0/3", "32.0.0.1"),
    ("64.0.0.0/2", "64.0.0.1"),
    ("128.0.0.0/1", "128.0.0.1"),
];
const LEGACY_SPLIT_ROUTE: (&str, &str) = ("0.0.0.0/1", "0.5.5.5");

/// Status record for one active helper-managed `utun` session (`proxy` or `vlan:<id>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperSessionStatus {
    pub key: String,
    pub utun_name: String,
    #[serde(default)]
    pub routes: Vec<String>,
}

/// Aggregated status snapshot returned by `TunHelperClient::status_detail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperStatus {
    pub active: bool,
    pub utun_name: Option<String>,
    pub sessions: Vec<HelperSessionStatus>,
}

impl HelperStatus {
    /// Returns every non-empty `utunN` interface currently owned by the helper.
    pub fn active_utun_names(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|s| !s.utun_name.is_empty())
            .map(|s| s.utun_name.clone())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HelperRequest {
    OpenTun {
        mtu: u16,
        #[serde(default)]
        bypass_ips: Vec<IpAddr>,
    },
    OpenVlanTun {
        vlan_id: String,
        mtu: u16,
        #[serde(default)]
        virtual_ipv4: Option<String>,
        #[serde(default)]
        virtual_ipv4_prefix: Option<u8>,
        #[serde(default)]
        virtual_ipv6: Option<String>,
        #[serde(default)]
        virtual_ipv6_prefix: Option<u8>,
        #[serde(default)]
        routes: Vec<String>,
    },
    SyncVlanRoutes {
        vlan_id: String,
        #[serde(default)]
        routes: Vec<String>,
    },
    CloseVlanTun {
        vlan_id: String,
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
    RoutesSynced {
        vlan_id: String,
        routes: Vec<String>,
    },
    Status {
        active: bool,
        utun_name: Option<String>,
        #[serde(default)]
        sessions: Vec<HelperSessionStatus>,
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

/// Applies and deterministically rolls back split routes/DNS (proxy) and VLAN routes.
pub trait RouteDnsOps: Send + Sync + 'static {
    /// Checks host routing prerequisites before allocating a proxy `utun` descriptor.
    fn preflight(&self, _own_utuns: &[String]) -> Result<()> {
        Ok(())
    }
    fn apply(
        &self,
        utun_name: &str,
        mtu: u16,
        bypass_ips: &[IpAddr],
        own_utuns: &[String],
    ) -> Result<()>;
    fn rollback(&self, utun_name: &str) -> Result<()>;
    /// Configures one dedicated Virtual LAN `utunN` and installs its requested CIDRs.
    fn apply_vlan(
        &self,
        _utun_name: &str,
        _cfg: &VlanInterfaceConfig,
        _routes: &[IpNet],
    ) -> Result<()> {
        Ok(())
    }
    /// Diff-only update of routes owned by one Virtual LAN `utunN`.
    fn sync_vlan_routes(
        &self,
        _utun_name: &str,
        _current: &[IpNet],
        desired: &[IpNet],
        _virtual_ipv6_net: Option<IpNet>,
    ) -> Result<Vec<IpNet>> {
        Ok(desired.to_vec())
    }
    /// Rolls back ONLY one Virtual LAN's owned routes without touching global proxy/DNS state.
    fn rollback_vlan(&self, _utun_name: &str, _owned: &[IpNet]) -> Result<()> {
        Ok(())
    }
    /// Recovers leftover route/DNS state persisted by a previously crashed helper process.
    fn recover_stale(&self) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct ActiveSessionEntry {
    id: u64,
    utun_name: String,
    routes: Vec<IpNet>,
    virtual_ipv6_net: Option<IpNet>,
}

type ActiveSessions = Arc<Mutex<BTreeMap<String, ActiveSessionEntry>>>;

fn vlan_session_key(vlan_id: &str) -> String {
    format!("vlan:{vlan_id}")
}

fn own_utun_names(sessions: &ActiveSessions) -> Vec<String> {
    sessions
        .lock()
        .expect("active_sessions")
        .values()
        .filter(|entry| !entry.utun_name.is_empty())
        .map(|entry| entry.utun_name.clone())
        .collect()
}

fn clear_active_session(sessions: &ActiveSessions, key: &str, id: u64) {
    let mut guard = sessions.lock().expect("active_sessions");
    if guard.get(key).is_some_and(|entry| entry.id == id) {
        guard.remove(key);
    }
}

enum OwnedSession {
    Proxy {
        id: u64,
        utun_name: String,
    },
    Vlan {
        key: String,
        id: u64,
        utun_name: String,
        routes: Vec<IpNet>,
    },
}

struct RollbackGuard {
    session: Option<OwnedSession>,
    active_sessions: ActiveSessions,
    ops: Arc<dyn RouteDnsOps>,
}

impl RollbackGuard {
    fn teardown(&mut self) {
        match self.session.take() {
            Some(OwnedSession::Proxy { id, utun_name }) => {
                let _ = self.ops.rollback(&utun_name);
                clear_active_session(&self.active_sessions, PROXY_SESSION_KEY, id);
            }
            Some(OwnedSession::Vlan {
                key,
                id,
                utun_name,
                routes,
            }) => {
                let _ = self.ops.rollback_vlan(&utun_name, &routes);
                clear_active_session(&self.active_sessions, &key, id);
            }
            None => {}
        }
    }
}

impl Drop for RollbackGuard {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Serves one authorized helper connection until `Close*` or abrupt peer EOF.
pub fn handle_helper_connection(
    stream: UnixStream,
    allowed_uid: u32,
    allocator: Arc<dyn UtunAllocator>,
    route_ops: Arc<dyn RouteDnsOps>,
) -> Result<()> {
    handle_helper_connection_shared(
        stream,
        allowed_uid,
        allocator,
        route_ops,
        Arc::new(Mutex::new(BTreeMap::new())),
        Arc::new(AtomicU64::new(1)),
    )
}

fn parse_vlan_iface_request(
    vlan_id: String,
    mtu: u16,
    v4: Option<String>,
    v4_prefix: Option<u8>,
    v6: Option<String>,
    v6_prefix: Option<u8>,
) -> Result<VlanInterfaceConfig> {
    let virtual_ipv4 = match (v4, v4_prefix) {
        (None, None) => None,
        (Some(ip), Some(prefix)) => {
            let addr: Ipv4Addr = ip
                .parse()
                .with_context(|| format!("invalid virtual_ipv4 '{ip}'"))?;
            Some((addr, prefix))
        }
        _ => bail!("virtual_ipv4 and virtual_ipv4_prefix must both be set or both omitted"),
    };
    let virtual_ipv6 = match (v6, v6_prefix) {
        (None, None) => None,
        (Some(ip), Some(prefix)) => {
            let addr: Ipv6Addr = ip
                .parse()
                .with_context(|| format!("invalid virtual_ipv6 '{ip}'"))?;
            Some((addr, prefix))
        }
        _ => bail!("virtual_ipv6 and virtual_ipv6_prefix must both be set or both omitted"),
    };
    let cfg = VlanInterfaceConfig {
        vlan_id,
        mtu,
        virtual_ipv4,
        virtual_ipv6,
    };
    cfg.validate()?;
    Ok(cfg)
}

fn send_error(raw_fd: i32, code: &str, message: impl Into<String>) -> Result<()> {
    let resp = HelperResponse::Error {
        code: code.to_owned(),
        message: message.into(),
    };
    send_response(raw_fd, &resp, None)
}

fn handle_helper_connection_shared(
    stream: UnixStream,
    allowed_uid: u32,
    allocator: Arc<dyn UtunAllocator>,
    route_ops: Arc<dyn RouteDnsOps>,
    active_sessions: ActiveSessions,
    next_id: Arc<AtomicU64>,
) -> Result<()> {
    let raw_fd = stream.as_raw_fd();
    if let Err(err) = verify_peer_uid(raw_fd, allowed_uid) {
        let _ = send_error(raw_fd, "unauthorized_peer", err.to_string());
        return Err(err.into());
    }

    let mut guard = RollbackGuard {
        session: None,
        active_sessions: Arc::clone(&active_sessions),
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
                send_error(raw_fd, "bad_request", err.to_string())?;
                continue;
            }
        };
        match req {
            HelperRequest::OpenTun { mtu, bypass_ips } => {
                if guard.session.is_some() {
                    send_error(
                        raw_fd,
                        "already_open",
                        "this control stream already owns a utun session",
                    )?;
                    continue;
                }
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let own_utuns = {
                    let mut active = active_sessions.lock().expect("active_sessions");
                    if active.contains_key(PROXY_SESSION_KEY) {
                        drop(active);
                        send_error(
                            raw_fd,
                            "already_open",
                            "a proxy utun session is already active",
                        )?;
                        continue;
                    }
                    let utuns: Vec<String> = active
                        .values()
                        .filter(|e| !e.utun_name.is_empty())
                        .map(|e| e.utun_name.clone())
                        .collect();
                    active.insert(
                        PROXY_SESSION_KEY.to_owned(),
                        ActiveSessionEntry {
                            id,
                            utun_name: String::new(),
                            routes: Vec::new(),
                            virtual_ipv6_net: None,
                        },
                    );
                    utuns
                };
                if let Err(err) = route_ops.preflight(&own_utuns) {
                    clear_active_session(&active_sessions, PROXY_SESSION_KEY, id);
                    send_error(raw_fd, "route_apply_failed", format!("{err:#}"))?;
                    continue;
                }
                let (utun_fd, utun_name) = match allocator.allocate(mtu) {
                    Ok(pair) => pair,
                    Err(err) => {
                        clear_active_session(&active_sessions, PROXY_SESSION_KEY, id);
                        send_error(raw_fd, "utun_alloc_failed", format!("{err:#}"))?;
                        continue;
                    }
                };
                {
                    let mut active = active_sessions.lock().expect("active_sessions");
                    if let Some(entry) = active.get_mut(PROXY_SESSION_KEY)
                        && entry.id == id
                    {
                        entry.utun_name = utun_name.clone();
                    }
                }
                let own_utuns_after = own_utun_names(&active_sessions);
                if let Err(err) = route_ops.apply(&utun_name, mtu, &bypass_ips, &own_utuns_after) {
                    let _ = route_ops.rollback(&utun_name);
                    clear_active_session(&active_sessions, PROXY_SESSION_KEY, id);
                    send_error(raw_fd, "route_apply_failed", format!("{err:#}"))?;
                    continue;
                }
                guard.session = Some(OwnedSession::Proxy {
                    id,
                    utun_name: utun_name.clone(),
                });
                let resp = HelperResponse::Opened { utun_name, mtu };
                send_response(raw_fd, &resp, Some(utun_fd.as_raw_fd()))?;
            }
            HelperRequest::OpenVlanTun {
                vlan_id,
                mtu,
                virtual_ipv4,
                virtual_ipv4_prefix,
                virtual_ipv6,
                virtual_ipv6_prefix,
                routes,
            } => {
                if guard.session.is_some() {
                    send_error(
                        raw_fd,
                        "already_open",
                        "this control stream already owns a utun session",
                    )?;
                    continue;
                }
                let cfg = match parse_vlan_iface_request(
                    vlan_id,
                    mtu,
                    virtual_ipv4,
                    virtual_ipv4_prefix,
                    virtual_ipv6,
                    virtual_ipv6_prefix,
                ) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        send_error(raw_fd, "bad_request", format!("{err:#}"))?;
                        continue;
                    }
                };
                let parsed_routes = match parse_and_normalize_routes(&routes) {
                    Ok(r) => r,
                    Err(err) => {
                        send_error(raw_fd, "bad_request", format!("{err:#}"))?;
                        continue;
                    }
                };
                let key = vlan_session_key(&cfg.vlan_id);
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                {
                    let mut active = active_sessions.lock().expect("active_sessions");
                    if active.contains_key(&key) {
                        drop(active);
                        send_error(
                            raw_fd,
                            "already_open",
                            format!("virtual_lan '{}' is already open", cfg.vlan_id),
                        )?;
                        continue;
                    }
                    active.insert(
                        key.clone(),
                        ActiveSessionEntry {
                            id,
                            utun_name: String::new(),
                            routes: Vec::new(),
                            virtual_ipv6_net: cfg.virtual_ipv6_net(),
                        },
                    );
                }
                let (utun_fd, utun_name) = match allocator.allocate(cfg.mtu) {
                    Ok(pair) => pair,
                    Err(err) => {
                        clear_active_session(&active_sessions, &key, id);
                        send_error(raw_fd, "utun_alloc_failed", format!("{err:#}"))?;
                        continue;
                    }
                };
                {
                    let mut active = active_sessions.lock().expect("active_sessions");
                    if let Some(entry) = active.get_mut(&key)
                        && entry.id == id
                    {
                        entry.utun_name = utun_name.clone();
                        entry.routes = parsed_routes.clone();
                    }
                }
                if let Err(err) = route_ops.apply_vlan(&utun_name, &cfg, &parsed_routes) {
                    let _ = route_ops.rollback_vlan(&utun_name, &parsed_routes);
                    clear_active_session(&active_sessions, &key, id);
                    send_error(raw_fd, "route_apply_failed", format!("{err:#}"))?;
                    continue;
                }
                guard.session = Some(OwnedSession::Vlan {
                    key,
                    id,
                    utun_name: utun_name.clone(),
                    routes: parsed_routes,
                });
                let resp = HelperResponse::Opened {
                    utun_name,
                    mtu: cfg.mtu,
                };
                send_response(raw_fd, &resp, Some(utun_fd.as_raw_fd()))?;
            }
            HelperRequest::SyncVlanRoutes { vlan_id, routes } => {
                let desired = match parse_and_normalize_routes(&routes) {
                    Ok(r) => r,
                    Err(err) => {
                        send_error(raw_fd, "bad_request", format!("{err:#}"))?;
                        continue;
                    }
                };
                let expected_key = vlan_session_key(&vlan_id);
                let Some(OwnedSession::Vlan {
                    key,
                    id,
                    utun_name,
                    routes: cur_routes,
                }) = guard.session.as_mut()
                else {
                    send_error(raw_fd, "not_open", "no VLAN session owned by this stream")?;
                    continue;
                };
                if key != &expected_key {
                    send_error(raw_fd, "wrong_session", "vlan_id does not match session")?;
                    continue;
                }
                let v6_net = active_sessions
                    .lock()
                    .expect("active_sessions")
                    .get(key)
                    .and_then(|e| e.virtual_ipv6_net);
                match route_ops.sync_vlan_routes(utun_name, cur_routes, &desired, v6_net) {
                    Ok(applied) => {
                        *cur_routes = applied.clone();
                        if let Some(entry) = active_sessions
                            .lock()
                            .expect("active_sessions")
                            .get_mut(key)
                            && entry.id == *id
                        {
                            entry.routes = applied.clone();
                        }
                        let resp = HelperResponse::RoutesSynced {
                            vlan_id,
                            routes: applied.iter().map(ToString::to_string).collect(),
                        };
                        send_response(raw_fd, &resp, None)?;
                    }
                    Err(err) => {
                        send_error(raw_fd, "route_apply_failed", format!("{err:#}"))?;
                    }
                }
            }
            HelperRequest::CloseVlanTun { vlan_id } => {
                let expected_key = vlan_session_key(&vlan_id);
                let matches = matches!(
                    guard.session.as_ref(),
                    Some(OwnedSession::Vlan { key, .. }) if key == &expected_key
                );
                if matches {
                    guard.teardown();
                } else {
                    send_error(raw_fd, "wrong_session", "vlan_id does not match session")?;
                    continue;
                }
                send_response(raw_fd, &HelperResponse::Closed, None)?;
                return Ok(());
            }
            HelperRequest::Status => {
                let (active, utun_name, sessions) = {
                    let cur = active_sessions.lock().expect("active_sessions");
                    let proxy = cur.get(PROXY_SESSION_KEY);
                    let active = proxy.is_some();
                    let utun_name = proxy
                        .filter(|e| !e.utun_name.is_empty())
                        .map(|e| e.utun_name.clone());
                    let sessions = cur
                        .iter()
                        .map(|(k, e)| HelperSessionStatus {
                            key: k.clone(),
                            utun_name: e.utun_name.clone(),
                            routes: e.routes.iter().map(ToString::to_string).collect(),
                        })
                        .collect();
                    (active, utun_name, sessions)
                };
                let resp = HelperResponse::Status {
                    active,
                    utun_name,
                    sessions,
                };
                send_response(raw_fd, &resp, None)?;
            }
            HelperRequest::CloseTun => {
                guard.teardown();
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

/// Binds and serves the helper Unix domain socket concurrently for status queries.
pub fn run_helper_server(
    socket_path: &Path,
    allowed_uid: u32,
    allocator: Arc<dyn UtunAllocator>,
    route_ops: Arc<dyn RouteDnsOps>,
) -> Result<()> {
    let _ = route_ops.recover_stale();
    let _ = std::fs::remove_file(socket_path);
    #[cfg(unix)]
    struct UmaskGuard(libc::mode_t);
    #[cfg(unix)]
    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            unsafe {
                libc::umask(self.0);
            }
        }
    }

    let listener = {
        #[cfg(unix)]
        let _umask = UmaskGuard(unsafe { libc::umask(0o177) });
        UnixListener::bind(socket_path)
            .with_context(|| format!("bind helper socket {}", socket_path.display()))?
    };
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let is_root = unsafe { libc::geteuid() == 0 };
        if is_root {
            let c_path = CString::new(socket_path.as_os_str().as_bytes())
                .context("helper socket path contains NUL byte")?;
            // Restrict socket strictly to allowed_uid without following symlinks.
            let rc = unsafe { libc::lchown(c_path.as_ptr(), allowed_uid, u32::MAX) };
            if rc != 0 {
                return Err(io::Error::last_os_error()).context("lchown helper socket");
            }
        }
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let active_sessions: ActiveSessions = Arc::new(Mutex::new(BTreeMap::new()));
    let next_id = Arc::new(AtomicU64::new(1));
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let allocator = Arc::clone(&allocator);
        let route_ops = Arc::clone(&route_ops);
        let active_sessions = Arc::clone(&active_sessions);
        let next_id = Arc::clone(&next_id);
        std::thread::spawn(move || {
            let _ = handle_helper_connection_shared(
                stream,
                allowed_uid,
                allocator,
                route_ops,
                active_sessions,
                next_id,
            );
        });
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

    /// Clones the underlying control stream for unexpected-EOF monitoring.
    pub fn try_clone_stream(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    /// Queries the helper daemon for full multi-session status without allocating a `utun`.
    pub fn status_detail(socket_path: &Path) -> Result<HelperStatus> {
        let stream = UnixStream::connect(socket_path)
            .with_context(|| format!("connect helper socket {}", socket_path.display()))?;
        let encoded = serde_json::to_vec(&HelperRequest::Status)?;
        send_json_with_optional_fd(stream.as_raw_fd(), &encoded, None)?;
        let (bytes, _) = recv_json_with_optional_fd(stream.as_raw_fd())?;
        let resp: HelperResponse = serde_json::from_slice(&bytes)?;
        match resp {
            HelperResponse::Status {
                active,
                utun_name,
                sessions,
            } => Ok(HelperStatus {
                active,
                utun_name,
                sessions,
            }),
            HelperResponse::Error { code, message } => {
                bail!("helper error ({code}): {message}")
            }
            other => bail!("unexpected helper status response: {other:?}"),
        }
    }

    /// Queries the helper daemon proxy slot without allocating a `utun` descriptor.
    pub fn status(socket_path: &Path) -> Result<(bool, Option<String>)> {
        let detail = Self::status_detail(socket_path)?;
        Ok((detail.active, detail.utun_name))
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

/// Unprivileged client handle owning one dedicated Virtual LAN `utunN` helper session.
#[derive(Debug)]
pub struct TunHelperVlanClient {
    stream: UnixStream,
    vlan_id: String,
    utun_name: String,
}

impl TunHelperVlanClient {
    /// Opens a dedicated Virtual LAN `utunN` and receives its fd via `SCM_RIGHTS`.
    pub fn open(
        socket_path: &Path,
        cfg: &VlanInterfaceConfig,
        routes: Vec<String>,
    ) -> Result<(Self, OwnedFd)> {
        cfg.validate()?;
        let stream = UnixStream::connect(socket_path)
            .with_context(|| format!("connect helper socket {}", socket_path.display()))?;
        let req = HelperRequest::OpenVlanTun {
            vlan_id: cfg.vlan_id.clone(),
            mtu: cfg.mtu,
            virtual_ipv4: cfg.virtual_ipv4.map(|(ip, _)| ip.to_string()),
            virtual_ipv4_prefix: cfg.virtual_ipv4.map(|(_, p)| p),
            virtual_ipv6: cfg.virtual_ipv6.map(|(ip, _)| ip.to_string()),
            virtual_ipv6_prefix: cfg.virtual_ipv6.map(|(_, p)| p),
            routes,
        };
        let encoded = serde_json::to_vec(&req)?;
        send_json_with_optional_fd(stream.as_raw_fd(), &encoded, None)?;
        let (bytes, maybe_fd) = recv_json_with_optional_fd(stream.as_raw_fd())?;
        let resp: HelperResponse = serde_json::from_slice(&bytes)?;
        match (resp, maybe_fd) {
            (HelperResponse::Opened { utun_name, .. }, Some(fd)) => Ok((
                Self {
                    stream,
                    vlan_id: cfg.vlan_id.clone(),
                    utun_name,
                },
                fd,
            )),
            (HelperResponse::Error { code, message }, _) => {
                bail!("helper error ({code}): {message}")
            }
            _ => bail!("helper returned Opened without SCM_RIGHTS utun descriptor"),
        }
    }

    pub fn vlan_id(&self) -> &str {
        &self.vlan_id
    }

    pub fn utun_name(&self) -> &str {
        &self.utun_name
    }

    /// Clones the underlying control stream for unexpected-EOF monitoring.
    pub fn try_clone_stream(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    /// Incrementally synchronizes routes owned by this VLAN's `utunN`.
    pub fn sync_routes(&self, routes: Vec<String>) -> Result<Vec<String>> {
        let req = HelperRequest::SyncVlanRoutes {
            vlan_id: self.vlan_id.clone(),
            routes,
        };
        let encoded = serde_json::to_vec(&req)?;
        send_json_with_optional_fd(self.stream.as_raw_fd(), &encoded, None)?;
        let (bytes, _) = recv_json_with_optional_fd(self.stream.as_raw_fd())?;
        let resp: HelperResponse = serde_json::from_slice(&bytes)?;
        match resp {
            HelperResponse::RoutesSynced { routes, .. } => Ok(routes),
            HelperResponse::Error { code, message } => {
                bail!("helper error ({code}): {message}")
            }
            other => bail!("unexpected helper sync response: {other:?}"),
        }
    }

    /// Requests graceful teardown of this VLAN's routes and `utunN`.
    pub fn close(self) -> Result<()> {
        let req = HelperRequest::CloseVlanTun {
            vlan_id: self.vlan_id,
        };
        let encoded = serde_json::to_vec(&req)?;
        send_json_with_optional_fd(self.stream.as_raw_fd(), &encoded, None)?;
        let (bytes, _) = recv_json_with_optional_fd(self.stream.as_raw_fd())?;
        let resp: HelperResponse = serde_json::from_slice(&bytes)?;
        match resp {
            HelperResponse::Closed => Ok(()),
            HelperResponse::Error { code, message } => {
                bail!("helper error ({code}): {message}")
            }
            other => bail!("unexpected helper close response: {other:?}"),
        }
    }
}

#[cfg(test)]
#[path = "tun_helper_tests.rs"]
mod tests;
