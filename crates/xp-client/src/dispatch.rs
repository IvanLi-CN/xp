//! Flow dispatch: every accepted socket becomes one routed outbound flow (ADR 0050).

use crate::routing::{CompiledRouting, FlowContext, ResolvedTarget, RoutingMode};
use arc_swap::ArcSwap;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpSocket;
use xp_transport::{Flow, Pool, Target};

const DIRECT_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One complete routing generation: mode, compiled rules, and (when needed) the selected
/// transport pool. Replaced atomically on `Activate`; established flows keep the snapshot they
/// were opened with.
pub struct RoutingSnapshot {
    pub mode: RoutingMode,
    pub rules: CompiledRouting,
    /// Endpoint pools keyed by endpoint id; the legacy single server uses the empty id.
    pub pools: HashMap<String, Arc<Pool>>,
    /// Endpoint selected for the legacy `PROXY` alias and the `GLOBAL` default.
    pub selected_endpoint: Option<String>,
    pub wan_iface: Option<String>,
    /// Identifies the selected endpoint without resolving it, so a mode/rule-only change does
    /// not discard the DNS cache while an endpoint replacement still does.
    pub endpoint_key: Option<String>,
}

impl RoutingSnapshot {
    pub fn decide(&self, context: &FlowContext<'_>) -> ResolvedTarget {
        let target = self.rules.decide(self.mode, context);
        match self.rules.resolve(&target) {
            ResolvedTarget::Proxy => self
                .selected_endpoint
                .clone()
                .map(ResolvedTarget::Endpoint)
                .unwrap_or(ResolvedTarget::Proxy),
            other => other,
        }
    }

    /// DNS follows the mode: direct uses the WAN directly; a policy with no endpoint pool
    /// (all rules/groups direct or reject) also uses the WAN so it does not need a tunnel.
    fn dns_direct(&self) -> bool {
        self.mode == RoutingMode::Direct || self.pools.is_empty()
    }

    fn pool_for(&self, id: &str) -> Option<&Arc<Pool>> {
        self.pools.get(id)
    }
}

/// Wraps the shared routing snapshot so the stack and resolver depend on one type.
pub struct Dispatcher {
    snapshot: ArcSwap<RoutingSnapshot>,
}

impl Dispatcher {
    pub fn new(snapshot: RoutingSnapshot) -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(snapshot),
        }
    }

    /// Installs a new snapshot for subsequent dials. Returns true when the selected endpoint
    /// changed, which is when the resolver's answers must be discarded.
    pub fn replace(&self, snapshot: RoutingSnapshot) -> bool {
        let previous = self.snapshot.load_full();
        let endpoint_changed = previous.endpoint_key != snapshot.endpoint_key;
        self.snapshot.store(Arc::new(snapshot));
        endpoint_changed
    }

    pub fn snapshot(&self) -> Arc<RoutingSnapshot> {
        self.snapshot.load_full()
    }

    /// Opens one already-decided flow using the snapshot that chose its path.
    pub async fn connect_routed(
        &self,
        snapshot: &RoutingSnapshot,
        target: &Target,
        decision: ResolvedTarget,
    ) -> io::Result<Flow> {
        match decision {
            ResolvedTarget::Direct => direct_connect(target, snapshot.wan_iface.as_deref()).await,
            ResolvedTarget::Proxy => {
                let id = snapshot
                    .selected_endpoint
                    .as_deref()
                    .ok_or_else(|| io::Error::other("no endpoint configured for proxy traffic"))?;
                connect_pool(snapshot, id, target).await
            }
            ResolvedTarget::Endpoint(id) => connect_pool(snapshot, &id, target).await,
            ResolvedTarget::Reject => Err(io::Error::other("flow rejected by policy")),
        }
    }

    /// Opens the DNS upstream connection. DNS is deliberately not matched against the rule
    /// table: the selected mode picks its path, which keeps resolution from recursing.
    pub async fn connect_dns(&self, target: &Target) -> io::Result<Flow> {
        let snapshot = self.snapshot.load_full();
        if snapshot.dns_direct() {
            direct_connect(target, snapshot.wan_iface.as_deref()).await
        } else {
            let pool = snapshot
                .selected_endpoint
                .as_deref()
                .and_then(|id| snapshot.pool_for(id))
                .or_else(|| snapshot.pools.values().next())
                .ok_or_else(|| io::Error::other("no endpoint configured for DNS upstream"))?;
            pool.connect(target)
                .await
                .map_err(|error| io::Error::other(error.to_string()))
        }
    }
}

async fn connect_pool(snapshot: &RoutingSnapshot, id: &str, target: &Target) -> io::Result<Flow> {
    let pool = snapshot
        .pool_for(id)
        .ok_or_else(|| io::Error::other(format!("endpoint {id} has no transport pool")))?;
    pool.connect(target)
        .await
        .map_err(|error| io::Error::other(error.to_string()))
}

async fn direct_connect(target: &Target, wan_iface: Option<&str>) -> io::Result<Flow> {
    let ip: IpAddr = target
        .host
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "direct target is not an IP"))?;
    let address = SocketAddr::new(ip, target.port);
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    if let Some(iface) = wan_iface {
        bind_device(&socket, iface)?;
    }
    let stream = tokio::time::timeout(DIRECT_DIAL_TIMEOUT, socket.connect(address))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "direct dial timed out"))??;
    Ok(Box::new(stream))
}

#[cfg(target_os = "linux")]
fn bind_device(socket: &TcpSocket, iface: &str) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let name = iface.as_bytes();
    if name.is_empty() || name.len() >= 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid interface name",
        ));
    }
    // SAFETY: the option value is a readable slice of `name` and its length is passed
    // alongside; the socket fd is valid for the duration of the call.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            name.as_ptr().cast(),
            name.len() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn bind_device(_socket: &TcpSocket, _iface: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "binding a socket to an interface requires Linux",
    ))
}
