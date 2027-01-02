//! DNS upstream transport: direct protected UDP/TCP, rule and proxy egress (ADR 0062).

use crate::dispatch::Dispatcher;
use crate::dns::{
    BOOTSTRAP_UDP_TIMEOUT, UPSTREAM_TIMEOUT, bootstrap_socket, resolve_host_protected,
};
use crate::dns_codec::{TYPE_A, TYPE_AAAA, answers_the_question, parse_answers, parse_query};
use crate::dns_plan::{DnsEgress, DnsPlan, DnsServer};
use crate::fake_ip::FakeIpPool;
use crate::profile::ResourceProfile;
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinSet;
use xp_transport::{SocketProtector, Target};

pub(crate) fn build_fake_pool(range: &str, profile: ResourceProfile) -> FakeIpPool {
    let default_range = crate::config::default_fake_ip_range();
    FakeIpPool::new(range, profile.fake_ip_entries()).unwrap_or_else(|| {
        FakeIpPool::new(&default_range, profile.fake_ip_entries()).expect("default fake range")
    })
}

pub(crate) async fn resolve_host_with_bootstraps(
    host: &str,
    port: u16,
    bootstraps: &[SocketAddr],
    protector: Option<&dyn SocketProtector>,
) -> io::Result<SocketAddr> {
    let mut last = None;
    for bootstrap in bootstraps {
        match resolve_host_protected(host, *bootstrap, protector).await {
            Ok(addresses) if !addresses.is_empty() => {
                return Ok(SocketAddr::new(addresses[0], port));
            }
            Ok(_) => {}
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("cannot resolve DNS server {host}"),
        )
    }))
}

fn parse_bootstraps(entries: &[String]) -> Vec<SocketAddr> {
    entries
        .iter()
        .filter_map(|raw| raw.trim().parse::<SocketAddr>().ok())
        .collect()
}

pub(crate) async fn resolve_server_entries(
    entries: &[String],
    default_nameserver: &[String],
    protector: Option<&dyn SocketProtector>,
) -> Option<SocketAddr> {
    let bootstraps = parse_bootstraps(default_nameserver);
    for raw in entries {
        let Some(server) = crate::dns_plan::parse_server(raw) else {
            continue;
        };
        if let Ok(ip) = server.host.parse::<IpAddr>() {
            return Some(SocketAddr::new(ip, server.port));
        }
        if let Ok(address) =
            resolve_host_with_bootstraps(&server.host, server.port, &bootstraps, protector).await
        {
            return Some(address);
        }
    }
    None
}

pub(crate) async fn resolve_policy_or_entries(
    policy: &BTreeMap<String, Vec<String>>,
    host: &str,
    entries: &[String],
    default_nameserver: &[String],
    protector: Option<&dyn SocketProtector>,
) -> Option<SocketAddr> {
    if let Some((_, servers)) = policy
        .iter()
        .find(|(pattern, _)| crate::dns_plan::domain_matches(pattern, host))
        && let Some(address) = resolve_server_entries(servers, default_nameserver, protector).await
    {
        return Some(address);
    }
    resolve_server_entries(entries, default_nameserver, protector).await
}

pub(crate) async fn resolve_dns_server_addr(
    server: &DnsServer,
    plan: &DnsPlan,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<SocketAddr> {
    if let Ok(ip) = server.host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, server.port));
    }
    let key = (server.host.clone(), server.port);
    if let Some(address) = plan
        .server_addr_cache
        .lock()
        .expect("dns server cache")
        .get(&key)
        .copied()
    {
        return Ok(address);
    }
    let address = resolve_host_with_bootstraps(
        &server.host,
        server.port,
        &plan.default_nameserver,
        protector,
    )
    .await?;
    plan.server_addr_cache
        .lock()
        .expect("dns server cache")
        .insert(key, address);
    Ok(address)
}

async fn query_one(
    plan: Arc<DnsPlan>,
    server: DnsServer,
    query: Vec<u8>,
    dispatcher: Arc<Dispatcher>,
) -> io::Result<Vec<u8>> {
    tokio::time::timeout(
        UPSTREAM_TIMEOUT,
        query_server_plan(plan, server, query, dispatcher),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dns upstream timed out"))?
}

pub(crate) async fn query_servers(
    servers: &[DnsServer],
    query: &[u8],
    dispatcher: &Arc<Dispatcher>,
    plan: Arc<DnsPlan>,
) -> io::Result<Vec<u8>> {
    if servers.is_empty() {
        return Err(io::Error::other("no DNS server configured"));
    }
    if servers.len() == 1 {
        let response = query_one(
            Arc::clone(&plan),
            servers[0].clone(),
            query.to_vec(),
            Arc::clone(dispatcher),
        )
        .await?;
        return validate_response(query, &response);
    }
    let mut set = JoinSet::new();
    for server in servers {
        let plan = Arc::clone(&plan);
        let query = query.to_vec();
        let dispatcher = Arc::clone(dispatcher);
        let server = server.clone();
        set.spawn(query_one(plan, server, query, dispatcher));
    }
    let parsed = parse_query(query);
    let address_query = parsed
        .as_ref()
        .is_some_and(|parsed| matches!(parsed.qtype, TYPE_A | TYPE_AAAA));
    let mut negative = None;
    let mut last = None;
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok(response)) => match validate_response(query, &response) {
                Ok(response) => {
                    let positive = !address_query
                        || (response.get(3).map_or(0, |byte| byte & 0x0f) == 0
                            && parsed.as_ref().is_some_and(|parsed| {
                                parse_answers(&response, parsed.qtype)
                                    .is_some_and(|(addresses, _)| !addresses.is_empty())
                            }));
                    if positive {
                        set.abort_all();
                        return Ok(response);
                    }
                    negative = Some(response);
                }
                Err(error) => last = Some(error),
            },
            Ok(Err(error)) => last = Some(error),
            Err(error) => last = Some(io::Error::other(error)),
        }
    }
    if let Some(response) = negative {
        return Ok(response);
    }
    Err(last.unwrap_or_else(|| io::Error::other("all DNS servers failed")))
}

fn validate_response(query: &[u8], response: &[u8]) -> io::Result<Vec<u8>> {
    let Some(parsed) = parse_query(query) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid dns query",
        ));
    };
    if !answers_the_question(query, &parsed, response) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dns response did not answer the query",
        ));
    }
    let rcode = response.get(3).map_or(0, |byte| byte & 0x0f);
    if !matches!(rcode, 0 | 3) {
        return Err(io::Error::other(format!("dns upstream rcode {rcode}")));
    }
    Ok(response.to_vec())
}

pub(crate) async fn query_server_plan(
    plan: Arc<DnsPlan>,
    server: DnsServer,
    query: Vec<u8>,
    dispatcher: Arc<Dispatcher>,
) -> io::Result<Vec<u8>> {
    let snapshot = dispatcher.snapshot();
    let protector = snapshot.protector.as_deref();
    let addr = resolve_dns_server_addr(&server, &plan, protector).await?;
    let target = Target::new(addr.ip().to_string(), addr.port());
    if matches!(server.egress, DnsEgress::Direct) && !server.tcp_only {
        match direct_udp_exchange(addr, &query, protector).await {
            Ok(response) if response.get(2).is_some_and(|byte| byte & 0x02 != 0) => {
                let flow = crate::dispatch::direct_connect(&target, protector, addr).await?;
                return tcp_dns_exchange(flow, &query).await;
            }
            Ok(response) => return Ok(response),
            Err(_) => {
                let flow = crate::dispatch::direct_connect(&target, protector, addr).await?;
                return tcp_dns_exchange(flow, &query).await;
            }
        }
    }
    let flow = dispatcher
        .connect_dns_egress(&target, &server.egress)
        .await?;
    tcp_dns_exchange(flow, &query).await
}

pub(crate) async fn direct_udp_exchange(
    addr: SocketAddr,
    query: &[u8],
    protector: Option<&dyn SocketProtector>,
) -> io::Result<Vec<u8>> {
    let socket = bootstrap_socket(addr, protector).await?;
    socket.send(query).await?;
    let mut buf = vec![0u8; 4096];
    let size = tokio::time::timeout(BOOTSTRAP_UDP_TIMEOUT, socket.recv(&mut buf))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dns udp timed out"))??;
    Ok(buf[..size].to_vec())
}

pub(crate) async fn tcp_dns_exchange(
    mut flow: xp_transport::Flow,
    query: &[u8],
) -> io::Result<Vec<u8>> {
    let len = u16::try_from(query.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "query too long"))?
        .to_be_bytes();
    flow.write_all(&len).await?;
    flow.write_all(query).await?;
    let mut len_buf = [0u8; 2];
    flow.read_exact(&mut len_buf).await?;
    let size = usize::from(u16::from_be_bytes(len_buf));
    if size < 12 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short dns response",
        ));
    }
    let mut response = vec![0u8; size];
    flow.read_exact(&mut response).await?;
    let _ = flow.shutdown().await;
    Ok(response)
}
