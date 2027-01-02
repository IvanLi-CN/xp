//! Local mixed-proxy inbound entries and port allocation.

use crate::config::{ClientConfig, Endpoint};
use crate::ingress_config::{ClientIngressConfig, LocalInboundConfig, LocalInboundTarget};
use crate::policy_groups::ProxyGroup;
use crate::routing::PolicyTarget;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// An entry the local inbound list can bind a port to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInboundEntry {
    pub key: String,
    pub label: String,
    pub target: LocalInboundTarget,
    pub available: bool,
    pub config: LocalInboundConfig,
}

/// Whether an endpoint is a current Access Point: a direct, non-chained egress entry.
///
/// The protocol set is not fixed; any direct, non-chained egress endpoint is an Access Point.
fn is_access_point(endpoint: &Endpoint) -> bool {
    endpoint.server.dialer_proxy.is_none()
}

/// Whether a policy group is one of the current per-node `🛬 {base}` landing groups.
///
/// The wildcard `🛬 *` is a notation for all such groups, never a literal group entry.
fn is_landing_group(group: &ProxyGroup) -> bool {
    !group.hidden && group.name.starts_with("🛬 ") && group.name != "🛬 *"
}

pub fn target_policy_target(target: &LocalInboundTarget) -> PolicyTarget {
    match target {
        LocalInboundTarget::LandingGroup { name } => PolicyTarget::Group(name.clone()),
        LocalInboundTarget::AccessPoint { endpoint_id, .. } => {
            PolicyTarget::Endpoint(endpoint_id.clone())
        }
    }
}

/// Builds the ordered entry list: current `🛬 {base}` landing groups, current Access Points, then
/// retained unavailable entries that still carry meaningful configuration.
pub fn entries(config: &ClientConfig) -> Vec<LocalInboundEntry> {
    let stored: BTreeMap<String, &LocalInboundConfig> = config
        .ingress
        .as_ref()
        .into_iter()
        .flat_map(|ingress| ingress.local_inbounds.iter())
        .map(|entry| (entry.key(), entry))
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    for group in config
        .routing
        .proxy_groups
        .iter()
        .filter(|group| is_landing_group(group))
    {
        let target = LocalInboundTarget::LandingGroup {
            name: group.name.clone(),
        };
        let key = target.key();
        if !seen.insert(key.clone()) {
            continue;
        }
        let entry_config = stored
            .get(&key)
            .map(|entry| (*entry).clone())
            .unwrap_or_else(|| LocalInboundConfig {
                target: target.clone(),
                enabled: false,
                port: None,
            });
        out.push(LocalInboundEntry {
            key,
            label: group.name.clone(),
            target,
            available: !group.proxies.is_empty(),
            config: entry_config,
        });
    }

    for endpoint in config
        .endpoints
        .iter()
        .filter(|endpoint| is_access_point(endpoint))
    {
        let target = LocalInboundTarget::AccessPoint {
            endpoint_id: endpoint.id.clone(),
            name: endpoint.name.clone(),
        };
        let key = target.key();
        if !seen.insert(key.clone()) {
            continue;
        }
        let entry_config = stored
            .get(&key)
            .map(|entry| {
                let mut entry = (*entry).clone();
                entry.target = target.clone();
                entry
            })
            .unwrap_or_else(|| LocalInboundConfig {
                target: target.clone(),
                enabled: false,
                port: None,
            });
        out.push(LocalInboundEntry {
            key,
            label: endpoint.name.clone(),
            target,
            available: true,
            config: entry_config,
        });
    }

    let mut retained: Vec<LocalInboundConfig> = config
        .ingress
        .as_ref()
        .into_iter()
        .flat_map(|ingress| ingress.local_inbounds.iter())
        .filter(|entry| !seen.contains(&entry.key()))
        .filter(|entry| entry.enabled || entry.port.is_some())
        .cloned()
        .collect();
    retained.sort_by_key(|a| (a.target.label(), a.key()));
    for entry_config in retained {
        let target = entry_config.target.clone();
        out.push(LocalInboundEntry {
            key: entry_config.key(),
            label: target.label(),
            target,
            available: false,
            config: entry_config,
        });
    }
    out
}

pub fn find_entry(config: &ClientConfig, key: &str) -> Option<LocalInboundEntry> {
    entries(config).into_iter().find(|entry| entry.key == key)
}

pub fn ensure_config<'a>(
    ingress: &'a mut ClientIngressConfig,
    entry: &LocalInboundEntry,
) -> &'a mut LocalInboundConfig {
    if !ingress
        .local_inbounds
        .iter()
        .any(|stored| stored.key() == entry.key)
    {
        ingress.local_inbounds.push(entry.config.clone());
    }
    let stored = ingress
        .local_inbounds
        .iter_mut()
        .find(|stored| stored.key() == entry.key)
        .expect("entry inserted above");
    stored.target = entry.target.clone();
    stored
}

pub fn bind_addr(port: u16, allow_lan: bool) -> SocketAddr {
    let ip = if allow_lan {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    SocketAddr::new(ip, port)
}

/// Whether all client inbound listeners accept LAN peers.
pub fn allow_lan(config: &ClientConfig) -> bool {
    config
        .ingress
        .as_ref()
        .is_some_and(|ingress| ingress.allow_lan)
}

/// Actual bind address of the system proxy inbound port.
pub fn mixed_listen_bind_addr(config: &ClientConfig) -> SocketAddr {
    match config.ingress.as_ref() {
        Some(ingress) if ingress.allow_lan => SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            ingress.mixed_listen.port(),
        ),
        Some(ingress) => ingress.mixed_listen,
        None => SocketAddr::from((Ipv4Addr::LOCALHOST, 7890)),
    }
}

/// Picks an OS-assigned system proxy port that conflicts with no local inbound entry.
pub fn allocate_mixed_listen_port(config: &ClientConfig) -> Result<u16> {
    let bind_ip = match config.ingress.as_ref() {
        Some(ingress) if ingress.allow_lan => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        Some(ingress) => ingress.mixed_listen.ip(),
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    allocate_port_for(config, bind_ip, "system proxy port")
}

/// Validates a system proxy port against local inbound entries and optionally the OS.
pub fn validate_mixed_listen_port(
    config: &ClientConfig,
    port: u16,
    check_bind: bool,
) -> Result<()> {
    anyhow::ensure!(port != 0, "system proxy port is 0");
    check_port_conflicts(config, port, None, false)?;
    let bind_ip = match config.ingress.as_ref() {
        Some(ingress) if ingress.allow_lan => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        Some(ingress) => ingress.mixed_listen.ip(),
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    validate_port_bind(bind_ip, port, check_bind)
}

/// Binds a TCP listener while rejecting an active listener on the same port.
///
/// The first bind attempts without address reuse so an active listener always fails closed;
/// after a conflict-free bind, Unix listeners enable reuse before listening so future restarts
/// can reuse `TIME_WAIT` sockets. If the first bind fails on Unix, a probe rejects a live
/// listener, then a second bind with `SO_REUSEADDR` is attempted. Ambiguous probe failures are
/// resolved by that bind attempt, which still fails against a live listener.
pub fn bind_listener(addr: SocketAddr) -> Result<std::net::TcpListener> {
    match bind_with_reuse(addr, false) {
        Ok(listener) => Ok(listener),
        Err(first) if first.kind() == io::ErrorKind::AddrInUse && addr.port() != 0 => {
            #[cfg(unix)]
            {
                if port_has_listener(addr) == ListenerProbe::Present {
                    anyhow::bail!("bind local inbound {addr}: address already in use");
                }
                if let Ok(listener) = bind_with_reuse(addr, true) {
                    return Ok(listener);
                }
            }
            Err(first).with_context(|| format!("bind local inbound {addr}"))
        }
        Err(error) => Err(error).with_context(|| format!("bind local inbound {addr}")),
    }
}

fn bind_with_reuse(addr: SocketAddr, reuse: bool) -> io::Result<std::net::TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    socket.set_reuse_address(reuse)?;
    socket.bind(&addr.into())?;
    // Enable address reuse after a conflict-free bind so accepted connections inherit it and
    // later restarts can reuse TIME_WAIT sockets without probing before claiming the port.
    #[cfg(unix)]
    if !reuse {
        socket.set_reuse_address(true)?;
    }
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListenerProbe {
    Present,
    Absent,
    Inconclusive,
}

#[cfg(unix)]
fn port_has_listener(addr: SocketAddr) -> ListenerProbe {
    let mut addresses = Vec::new();
    if addr.ip().is_unspecified() {
        if addr.is_ipv4() {
            addresses.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
            addresses.extend(local_ipv4_addresses().into_iter().map(IpAddr::V4));
        } else {
            addresses.push(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST));
        }
    } else {
        addresses.push(addr.ip());
    }
    addresses.sort();
    addresses.dedup();
    for ip in addresses {
        let probe = SocketAddr::new(ip, addr.port());
        match std::net::TcpStream::connect_timeout(&probe, Duration::from_millis(120)) {
            Ok(_) => return ListenerProbe::Present,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::AddrNotAvailable
                ) => {}
            // Ambiguous probe failures still fall through to the reuse bind, which fails if a
            // live listener actually owns the port.
            Err(_) => return ListenerProbe::Inconclusive,
        }
    }
    ListenerProbe::Absent
}

#[cfg(unix)]
fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    let mut addresses = Vec::new();
    // SAFETY: `getifaddrs` allocates a linked list freed by `freeifaddrs`; each node is
    // checked for a non-null IPv4 `sockaddr` before reading it.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return addresses;
        }
        let mut current = list;
        while !current.is_null() {
            let entry = &*current;
            if !entry.ifa_addr.is_null() && (*entry.ifa_addr).sa_family as i32 == libc::AF_INET {
                let sin = &*(entry.ifa_addr as *const libc::sockaddr_in);
                addresses.push(Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()));
            }
            current = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    addresses
}

/// Picks an OS-assigned port that is not reserved by the system proxy port or another entry.
pub fn allocate_port(config: &ClientConfig) -> Result<u16> {
    let bind_ip = if allow_lan(config) {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    allocate_port_for(config, bind_ip, "local inbound port")
}

/// Validates a manually selected port against the configuration and the OS.
pub fn validate_port(config: &ClientConfig, key: &str, port: u16) -> Result<()> {
    anyhow::ensure!(port != 0, "local inbound port is 0");
    check_port_conflicts(config, port, Some(key), true)?;
    let bind_ip = if allow_lan(config) {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    validate_port_bind(bind_ip, port, true)
}

fn reserved_ports(config: &ClientConfig) -> BTreeSet<u16> {
    let mut reserved = BTreeSet::new();
    if let Some(ingress) = config.ingress.as_ref() {
        reserved.insert(ingress.mixed_listen.port());
        reserved.extend(ingress.local_inbounds.iter().filter_map(|entry| entry.port));
    }
    reserved
}

fn allocate_port_for(config: &ClientConfig, bind_ip: IpAddr, label: &str) -> Result<u16> {
    let reserved = reserved_ports(config);
    for _ in 0..128 {
        let listener = bind_listener(SocketAddr::new(bind_ip, 0))?;
        let port = listener
            .local_addr()
            .with_context(|| format!("{label} local_addr"))?
            .port();
        if port != 0 && !reserved.contains(&port) {
            return Ok(port);
        }
    }
    bail!("no available {label}")
}

fn check_port_conflicts(
    config: &ClientConfig,
    port: u16,
    skip_entry_key: Option<&str>,
    check_mixed: bool,
) -> Result<()> {
    let Some(ingress) = config.ingress.as_ref() else {
        return Ok(());
    };
    if check_mixed {
        anyhow::ensure!(
            port != ingress.mixed_listen.port(),
            "port {port} conflicts with local proxy port {}",
            ingress.mixed_listen.port()
        );
    }
    for entry in &ingress.local_inbounds {
        if skip_entry_key.is_some_and(|key| entry.key() == key) {
            continue;
        }
        anyhow::ensure!(
            entry.port != Some(port),
            "port {port} conflicts with entry '{}'",
            entry.key()
        );
    }
    Ok(())
}

fn validate_port_bind(bind_ip: IpAddr, port: u16, check_bind: bool) -> Result<()> {
    if !check_bind {
        return Ok(());
    }
    let addr = SocketAddr::new(bind_ip, port);
    bind_listener(addr).with_context(|| format!("port {port} is unavailable on {addr}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DnsConfig, LimitsConfig, ServerConfig, TransportConfig, TunConfig};
    use crate::routing::RoutingConfig;

    fn endpoint(
        id: &str,
        name: &str,
        transport: TransportConfig,
        dialer_proxy: Option<&str>,
    ) -> Endpoint {
        Endpoint {
            id: id.to_owned(),
            name: name.to_owned(),
            node_id: None,
            node_name: None,
            region: None,
            server: ServerConfig {
                address: "198.51.100.10:443".to_owned(),
                transport,
                dialer_proxy: dialer_proxy.map(str::to_owned),
            },
        }
    }

    fn config() -> ClientConfig {
        ClientConfig {
            schema_version: 1,
            wan_iface: None,
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 256,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                upstream: "1.1.1.1:53".into(),
                bootstrap_upstream: None,
                cache_entries: 128,
            },
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            projection: None,
            reality_private_key: None,
            vlan_peer_private_key: None,
            vlan_peer_name: None,
            vlan_mounts: BTreeMap::new(),
            ingress: Some(ClientIngressConfig::default()),
            routing: RoutingConfig::default(),
        }
    }

    fn reality() -> TransportConfig {
        TransportConfig::Reality {
            server_name: "example.com".into(),
            server_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            short_id: "0123456789abcdef".into(),
            path: "/xp".into(),
            uuid: "00000000-0000-0000-0000-000000000000".into(),
        }
    }

    fn hy2() -> TransportConfig {
        TransportConfig::Hysteria2 {
            server_name: "example.com".into(),
            auth: "secret".into(),
            cert_pin_sha256: None,
            obfs_password: None,
            allow_insecure: false,
        }
    }

    fn ss() -> TransportConfig {
        TransportConfig::Ss2022 {
            server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".into(),
            user_psk: "AgICAgICAgICAgICAgICAg==".into(),
        }
    }

    fn group(name: &str, proxies: &[&str], hidden: bool) -> crate::policy_groups::ProxyGroup {
        crate::policy_groups::ProxyGroup {
            name: name.to_owned(),
            kind: crate::policy_groups::GroupType::Select,
            proxies: proxies.iter().map(|proxy| (*proxy).to_owned()).collect(),
            url: None,
            interval: None,
            tolerance: None,
            timeout: None,
            default_selected: None,
            strategy: None,
            lazy: true,
            max_failed_times: None,
            hidden,
            disable_udp: false,
        }
    }

    #[test]
    fn entries_include_landing_groups_and_exclude_aggregates_and_wildcard() {
        let mut cfg = config();
        cfg.routing.proxy_groups = vec![
            group("🛬 us3", &["ep-r"], false),
            group("🔒 落地", &["🛬 us3"], false),
            group("🤯 落地", &["ep-r"], true),
            group("🛬 hidden", &["ep-r"], true),
            group("🛬 *", &["ep-r"], false),
            group("🛬 hk2", &[], false),
        ];
        let entries = entries(&cfg);
        let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(labels, vec!["🛬 us3", "🛬 hk2"]);
        assert_eq!(entries[0].key, "landing:🛬 us3");
        assert!(entries[0].available);
        assert!(!entries[1].available);
        assert!(matches!(
            target_policy_target(&entries[0].target),
            PolicyTarget::Group(name) if name == "🛬 us3"
        ));
    }

    #[test]
    fn removed_landing_group_is_retained_and_restored() {
        let mut cfg = config();
        cfg.routing.proxy_groups = vec![group("🛬 us3", &["ep-r"], false)];
        cfg.ingress
            .as_mut()
            .unwrap()
            .local_inbounds
            .push(LocalInboundConfig {
                target: LocalInboundTarget::LandingGroup {
                    name: "🛬 us3".into(),
                },
                enabled: true,
                port: Some(45679),
            });
        cfg.routing.proxy_groups.clear();
        let retained_entries = entries(&cfg);
        let retained = retained_entries
            .iter()
            .find(|entry| entry.key == "landing:🛬 us3")
            .expect("retained landing group");
        assert!(!retained.available);
        assert_eq!(retained.config.port, Some(45679));

        cfg.routing.proxy_groups = vec![group("🛬 us3", &["ep-r"], false)];
        let restored_entries = entries(&cfg);
        let restored = restored_entries
            .iter()
            .find(|entry| entry.key == "landing:🛬 us3")
            .expect("restored landing group");
        assert!(restored.available);
        assert_eq!(restored.config.port, Some(45679));
        assert!(restored.config.enabled);
    }

    #[test]
    fn entries_include_direct_access_points() {
        let mut cfg = config();
        cfg.endpoints = vec![
            endpoint("ep-r", "us3-reality", reality(), None),
            endpoint("ep-h", "us3-hy2", hy2(), None),
            endpoint("ep-s", "us3-ss", ss(), None),
            endpoint("ep-c", "us3-reality-chain", reality(), Some("🛣️ us3")),
        ];
        let entries = entries(&cfg);
        let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(labels, vec!["us3-reality", "us3-hy2", "us3-ss"]);
        assert!(entries[0].available);
        assert!(entries[0].config.port.is_none());
        assert!(!entries[0].config.enabled);
    }

    #[test]
    fn removed_access_point_is_retained_when_configured() {
        let mut cfg = config();
        cfg.endpoints = vec![endpoint("ep-r", "us3-reality", reality(), None)];
        let target = LocalInboundTarget::AccessPoint {
            endpoint_id: "ep-r".into(),
            name: "us3-reality".into(),
        };
        cfg.ingress
            .as_mut()
            .unwrap()
            .local_inbounds
            .push(LocalInboundConfig {
                target,
                enabled: true,
                port: Some(45678),
            });
        cfg.endpoints.clear();
        let entries = entries(&cfg);
        let retained = entries
            .iter()
            .find(|entry| entry.key == "ap:ep-r")
            .expect("retained");
        assert!(!retained.available);
        assert_eq!(retained.label, "us3-reality");
        assert_eq!(retained.config.port, Some(45678));
        assert!(retained.config.enabled);
    }

    #[test]
    fn allocation_and_validation_avoid_conflicts() {
        let mut cfg = config();
        cfg.ingress.as_mut().unwrap().mixed_listen = "127.0.0.1:40000".parse().unwrap();
        cfg.ingress
            .as_mut()
            .unwrap()
            .local_inbounds
            .push(LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "ep-a".into(),
                    name: "us3-a".into(),
                },
                enabled: false,
                port: Some(40001),
            });
        let port = allocate_port(&cfg).expect("allocate");
        assert_ne!(port, 40000);
        assert_ne!(port, 40001);
        let err = validate_port(&cfg, "other", 40000).unwrap_err();
        assert!(err.to_string().contains("conflicts"));
        let err = validate_port(&cfg, "other", 40001).unwrap_err();
        assert!(err.to_string().contains("conflicts"));
    }

    #[test]
    fn mixed_listen_bind_preserves_ipv6_loopback_and_normalizes_lan() {
        let mut cfg = config();
        {
            let ingress = cfg.ingress.as_mut().unwrap();
            ingress.allow_lan = false;
            ingress.mixed_listen = "[::1]:45670".parse().unwrap();
        }
        assert_eq!(
            mixed_listen_bind_addr(&cfg),
            "[::1]:45670".parse::<SocketAddr>().unwrap()
        );
        cfg.ingress.as_mut().unwrap().allow_lan = true;
        assert_eq!(
            mixed_listen_bind_addr(&cfg),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 45670)
        );
    }

    #[test]
    fn validate_mixed_listen_port_checks_bind_without_ingress() {
        let mut cfg = config();
        cfg.ingress = None;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind occupied");
        let port = listener.local_addr().expect("occupied addr").port();
        let err = validate_mixed_listen_port(&cfg, port, true).expect_err("occupied port");
        assert!(format!("{err:#}").contains("unavailable"), "{err:#}");
        drop(listener);
        validate_mixed_listen_port(&cfg, port, true).expect("released port");
    }

    #[tokio::test]
    async fn local_inbound_proxy_alias_pools_selected_endpoint_in_direct_mode() {
        let mut cfg = config();
        cfg.endpoints = vec![endpoint("ep-a", "us3-a", ss(), None)];
        cfg.selected = "ep-a".into();
        cfg.routing.mode = crate::routing::RoutingMode::Direct;
        cfg.routing.proxy_groups = vec![group("🛬 proxy", &["PROXY"], false)];
        cfg.ingress
            .as_mut()
            .unwrap()
            .local_inbounds
            .push(LocalInboundConfig {
                target: LocalInboundTarget::LandingGroup {
                    name: "🛬 proxy".into(),
                },
                enabled: true,
                port: Some(45671),
            });
        let snapshot =
            crate::config::build_routing_snapshot(&cfg, crate::profile::ResourceProfile::Soft)
                .await
                .expect("snapshot");
        assert!(
            snapshot.pools.contains_key("ep-a"),
            "local inbound PROXY alias must pool the selected endpoint"
        );
    }

    #[tokio::test]
    async fn local_inbound_fallback_to_proxy_pools_selected_endpoint_in_direct_mode() {
        let mut cfg = config();
        let mut bad = endpoint("ep-b", "us3-b", ss(), None);
        bad.server.address = "not-a-host-port".into();
        cfg.endpoints = vec![endpoint("ep-a", "us3-a", ss(), None), bad];
        cfg.selected = "ep-a".into();
        cfg.routing.mode = crate::routing::RoutingMode::Direct;
        cfg.routing.proxy_groups = vec![group("🛬 proxy", &["ep-b", "PROXY"], false)];
        cfg.routing
            .group_selections
            .insert("🛬 proxy".into(), "ep-b".into());
        cfg.ingress
            .as_mut()
            .unwrap()
            .local_inbounds
            .push(LocalInboundConfig {
                target: LocalInboundTarget::LandingGroup {
                    name: "🛬 proxy".into(),
                },
                enabled: true,
                port: Some(45671),
            });
        let snapshot =
            crate::config::build_routing_snapshot(&cfg, crate::profile::ResourceProfile::Soft)
                .await
                .expect("snapshot");
        assert!(
            snapshot.pools.contains_key("ep-a"),
            "local inbound PROXY fallback must pool the selected endpoint"
        );
        assert!(!snapshot.pools.contains_key("ep-b"));
    }

    #[tokio::test]
    async fn unresolved_local_inbound_access_point_is_isolated_in_direct_mode() {
        let mut cfg = config();
        cfg.dns.upstream = "127.0.0.1:9".into();
        let mut bad = endpoint("ep-bad", "us3-bad", ss(), None);
        bad.server.address = "bad.invalid:443".into();
        cfg.endpoints = vec![endpoint("ep-good", "us3-good", ss(), None), bad];
        cfg.selected = "ep-good".into();
        cfg.routing.mode = crate::routing::RoutingMode::Direct;
        cfg.ingress.as_mut().unwrap().local_inbounds.extend([
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "ep-bad".into(),
                    name: "us3-bad".into(),
                },
                enabled: true,
                port: Some(45672),
            },
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "ep-good".into(),
                    name: "us3-good".into(),
                },
                enabled: true,
                port: Some(45674),
            },
        ]);
        let protector = xp_transport::socket_protector_fn(|_, _| Ok(()));
        let snapshot = crate::config::build_routing_snapshot_with_protector(
            &cfg,
            crate::profile::ResourceProfile::Soft,
            None,
            Some(protector),
        )
        .await
        .expect("unresolved local inbound endpoint must not fail the snapshot");
        assert!(
            !snapshot.pools.contains_key("ep-bad"),
            "unresolved endpoint must have no pool"
        );
        assert!(
            snapshot.pools.contains_key("ep-good"),
            "other endpoints must still be pooled"
        );
        assert!(
            snapshot
                .pinned_target_error(&PolicyTarget::Endpoint("ep-bad".into()))
                .is_some()
        );
    }

    #[tokio::test]
    async fn retained_unavailable_access_point_does_not_fail_snapshot() {
        let mut cfg = config();
        cfg.endpoints = vec![endpoint("ep-a", "us3-a", ss(), None)];
        cfg.selected = "ep-a".into();
        cfg.routing.mode = crate::routing::RoutingMode::Direct;
        cfg.ingress
            .as_mut()
            .unwrap()
            .local_inbounds
            .push(LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "ep-missing".into(),
                    name: "missing".into(),
                },
                enabled: true,
                port: Some(45673),
            });
        let retained = entries(&cfg);
        assert!(retained.iter().any(|entry| {
            entry.key == "ap:ep-missing" && !entry.available && entry.config.enabled
        }));
        crate::config::build_routing_snapshot(&cfg, crate::profile::ResourceProfile::Soft)
            .await
            .expect("retained unavailable local inbound must not fail snapshot");
    }

    #[cfg(unix)]
    #[test]
    fn rebind_after_time_wait_and_reject_active_listener() {
        let listener = bind_listener("127.0.0.1:0".parse().expect("addr")).expect("bind");
        listener
            .set_nonblocking(false)
            .expect("blocking accept for test");
        let port = listener.local_addr().expect("local_addr").port();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (accepted, _) = listener.accept().expect("accept");
        drop(accepted);
        drop(client);
        drop(listener);

        let rebind = bind_listener(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
            .expect("TIME_WAIT port should rebind for LAN sharing");
        let error = bind_listener(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
            .expect_err("active listener must be rejected");
        assert!(error.to_string().contains("address already in use"));
        drop(rebind);
    }

    #[tokio::test]
    async fn pinned_decision_bypasses_rules_and_mode() {
        let mut cfg = config();
        cfg.endpoints = vec![
            endpoint("ep-a", "us3-a", ss(), None),
            endpoint("ep-b", "us3-b", ss(), None),
        ];
        cfg.selected = "ep-a".into();
        cfg.routing.mode = crate::routing::RoutingMode::Direct;
        cfg.routing.rules = vec!["MATCH,DIRECT".into()];
        cfg.routing.proxy_groups = vec![group("🛬 us3", &["ep-b"], false)];
        let snapshot =
            crate::config::build_routing_snapshot(&cfg, crate::profile::ResourceProfile::Soft)
                .await
                .expect("snapshot");
        let endpoint_decision = snapshot.decide_pinned(&PolicyTarget::Endpoint("ep-b".into()));
        assert_eq!(
            endpoint_decision.target,
            crate::routing::ResolvedTarget::Endpoint("ep-b".into())
        );
        let group_decision = snapshot.decide_pinned(&PolicyTarget::Group("🛬 us3".into()));
        assert_eq!(
            group_decision.target,
            crate::routing::ResolvedTarget::Endpoint("ep-b".into())
        );
        let missing_decision = snapshot.decide_pinned(&PolicyTarget::Endpoint("missing".into()));
        assert_eq!(
            missing_decision.target,
            crate::routing::ResolvedTarget::Endpoint("missing".into())
        );
    }
}
