//! Shared integration-test helpers for DNS, local proxy, and e2e tests.

use crate::config::{
    ClientConfig, DiagnosticsConfig, DnsConfig, LimitsConfig, SnifferConfig, TunConfig,
};
use crate::dispatch::Dispatcher;
use crate::dns::{Resolver, UDP_LIMIT};
use crate::dns_codec::{
    TYPE_A, build_error, build_query, build_response, parse_answers, parse_query,
};
use crate::metrics::Metrics;
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinHandle;

#[derive(Debug)]
pub(crate) struct NoopProtector;

impl xp_transport::SocketProtector for NoopProtector {
    #[cfg(unix)]
    fn protect_fd(&self, _fd: std::os::fd::RawFd, _is_ipv6: bool) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) enum MockReply {
    Addresses(Vec<IpAddr>, u32),
    Rcode(u8),
    Mismatch,
}

pub(crate) struct MockDns {
    pub(crate) addr: SocketAddr,
    pub(crate) queries: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for MockDns {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) async fn spawn_dns<F>(handler: F) -> MockDns
where
    F: Fn(&str, u16) -> Option<MockReply> + Send + Sync + 'static,
{
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind mock dns");
    let addr = socket.local_addr().expect("mock dns addr");
    let queries = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&queries);
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((size, peer)) = socket.recv_from(&mut buf).await {
            counter.fetch_add(1, Ordering::SeqCst);
            let request = &buf[..size];
            let Some(parsed) = parse_query(request) else {
                continue;
            };
            let Some(reply) = handler(&parsed.name, parsed.qtype) else {
                continue;
            };
            let response = match reply {
                MockReply::Addresses(addresses, ttl) => {
                    build_response(request, &parsed, &addresses, ttl, UDP_LIMIT)
                }
                MockReply::Rcode(rcode) => build_error(request, &parsed, rcode),
                MockReply::Mismatch => {
                    let other =
                        build_query(0x9999, "other.example", parsed.qtype).expect("other query");
                    let other_parsed = parse_query(&other).expect("other parse");
                    build_response(
                        &other,
                        &other_parsed,
                        &["203.0.113.66".parse().expect("ip")],
                        60,
                        UDP_LIMIT,
                    )
                }
            };
            let _ = socket.send_to(&response, peer).await;
        }
    });
    MockDns {
        addr,
        queries,
        task,
    }
}

pub(crate) async fn serve_dns_tcp_query<S>(stream: &mut S, ip: IpAddr) -> std::io::Result<()>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let qlen = usize::from(u16::from_be_bytes(len_buf));
    let mut query = vec![0u8; qlen];
    stream.read_exact(&mut query).await?;
    let parsed = parse_query(&query).ok_or_else(|| std::io::Error::other("bad dns query"))?;
    let addresses = if parsed.qtype == TYPE_A {
        vec![ip]
    } else {
        Vec::new()
    };
    let response = build_response(&query, &parsed, &addresses, 60, UDP_LIMIT);
    let rlen = (response.len() as u16).to_be_bytes();
    stream.write_all(&rlen).await?;
    stream.write_all(&response).await?;
    stream.flush().await?;
    Ok(())
}

pub(crate) fn answer_ip(ip: &str) -> MockReply {
    MockReply::Addresses(vec![ip.parse().expect("ip")], 60)
}

pub(crate) fn answer_server(ip: &'static str) -> impl Fn(&str, u16) -> Option<MockReply> {
    move |_name, qtype| match qtype {
        TYPE_A => Some(answer_ip(ip)),
        _ => Some(MockReply::Addresses(Vec::new(), 60)),
    }
}

pub(crate) fn config_with(
    dns: DnsConfig,
    sniffer: SnifferConfig,
    rules: Vec<String>,
) -> ClientConfig {
    config_with_mode(dns, sniffer, rules, RoutingMode::Rule)
}

pub(crate) fn config_with_mode(
    dns: DnsConfig,
    sniffer: SnifferConfig,
    rules: Vec<String>,
    mode: RoutingMode,
) -> ClientConfig {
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
        dns,
        sniffer,
        diagnostics: DiagnosticsConfig::default(),
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: BTreeMap::new(),
        ingress: None,
        routing: RoutingConfig {
            mode,
            rules,
            ..Default::default()
        },
    }
}

pub(crate) async fn dispatcher_for(config: &ClientConfig) -> Arc<Dispatcher> {
    let snapshot = crate::config::build_routing_snapshot(config, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    Arc::new(Dispatcher::new(snapshot))
}

pub(crate) async fn default_dispatcher() -> Arc<Dispatcher> {
    dispatcher_for(&config_with(
        DnsConfig::default(),
        SnifferConfig::default(),
        Vec::new(),
    ))
    .await
}

pub(crate) fn resolver_for(dns: &DnsConfig, geoip: &BTreeMap<String, Vec<String>>) -> Resolver {
    Resolver::with_config(
        dns,
        geoip,
        &SnifferConfig::default(),
        &DiagnosticsConfig::default(),
        ResourceProfile::Soft,
    )
}

pub(crate) async fn spawn_local_proxy_for_config(
    config: &ClientConfig,
    resolver: Arc<Resolver>,
    protector: Option<Arc<dyn xp_transport::SocketProtector>>,
) -> (
    crate::local_proxy::LocalProxyHandle,
    Arc<Dispatcher>,
    Arc<Metrics>,
) {
    let snapshot = crate::config::build_routing_snapshot_with_protector(
        config,
        ResourceProfile::Soft,
        None,
        protector,
    )
    .await
    .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let metrics = Arc::new(Metrics::new());
    let proxy = crate::local_proxy::spawn(
        "127.0.0.1:0".parse().unwrap(),
        Arc::clone(&dispatcher),
        resolver,
        Arc::clone(&metrics),
    )
    .await
    .expect("spawn proxy");
    (proxy, dispatcher, metrics)
}

pub(crate) fn a_query(name: &str) -> Vec<u8> {
    build_query(0x2222, name, TYPE_A).expect("query")
}

pub(crate) fn first_ip(response: &[u8], qtype: u16) -> Option<IpAddr> {
    parse_answers(response, qtype).and_then(|(addresses, _)| addresses.first().copied())
}

pub(crate) async fn echo_origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let addr = listener.local_addr().expect("echo addr");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let _ = stream.write_all(&buf[..n]).await;
                }
            });
        }
    });
    addr
}

pub(crate) async fn spawn_http_origin(body: &'static str) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, task)
}

pub(crate) async fn http_origin() -> SocketAddr {
    spawn_http_origin("pong").await.0
}

pub(crate) async fn socks5_connect(
    proxy: SocketAddr,
    ip: IpAddr,
    port: u16,
) -> std::io::Result<(TcpStream, u8)> {
    let mut stream = TcpStream::connect(proxy).await?;
    stream.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).await?;
    let IpAddr::V4(v4) = ip else {
        panic!("v4 target");
    };
    let mut request = vec![0x05, 0x01, 0x00, 0x01];
    request.extend_from_slice(&v4.octets());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;
    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await?;
    Ok((stream, reply[1]))
}
