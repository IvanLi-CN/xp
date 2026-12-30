//! smoltcp bridge over [`PacketIo`] (ADR 0048).
//!
//! The stack terminates TCP locally with the AnyIP capability enabled, so a socket in
//! `Listen` state accepts connections addressed to any destination address. Each accepted
//! socket is paired with a [`StackStream`]; the flow task pumps that stream into one
//! outbound [`xp_transport::Flow`] for the original destination. UDP port 53 is terminated
//! by the local resolver (ADR 0049), and so is TCP port 53 for clients that fall back to
//! length-prefixed DNS; every other UDP datagram is answered by smoltcp with ICMP port
//! unreachable.

use crate::dispatch::Dispatcher;
use crate::dns::Resolver;
use crate::metrics::Metrics;
use crate::packet_io::PacketIo;
use crate::routing::{FlowContext, ResolvedTarget};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::udp::UdpMetadata;
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as StackInstant;
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpProtocol, Ipv4Packet, Ipv6Packet, TcpPacket,
};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc};
use xp_transport::Target;

const TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_DATAGRAM: usize = 65_535;
const COPY_CHUNK: usize = 4 * 1024;
const DNS_PORT: u16 = 53;
/// Above the resolver's 5 s upstream budget plus a queue re-election, so a slow answer still
/// reaches the client as SERVFAIL instead of a cancelled session with no bytes written.
const DNS_TCP_TIMEOUT: Duration = Duration::from_secs(15);
const DNS_TCP_MAX: usize = 4096;

/// Stack parameters owned by configuration.
#[derive(Debug, Clone)]
pub struct NetstackConfig {
    /// Address assigned to the stack side of the TUN device.
    pub address: IpAddress,
    pub prefix_len: u8,
    pub mtu: usize,
    pub max_connections: usize,
    /// Per-direction buffer for one connection.
    pub buffer_bytes: usize,
    /// Datagrams the resolver may answer at once (profile-sized).
    pub dns_inflight: usize,
}

/// One userspace TCP/IP stack bound to one TUN device.
pub struct Netstack {
    iface: Interface,
    device: QueueDevice,
    sockets: SocketSet<'static>,
    listeners: HashMap<u16, Vec<Listener>>,
    conns: Vec<Conn>,
    udp_handle: Option<SocketHandle>,
    dns_rx: mpsc::UnboundedReceiver<DnsReply>,
    dns_tx: mpsc::UnboundedSender<DnsReply>,
    dns_permits: Arc<Semaphore>,
    wake: Arc<Notify>,
    config: NetstackConfig,
    metrics: Arc<Metrics>,
}

struct Conn {
    handle: SocketHandle,
    shared: Arc<ConnShared>,
    last_seen: Instant,
    close_sent: bool,
}

/// A socket waiting for a handshake. Its age is the only bound it has: nothing else
/// reaps a listener that never reaches `Established`.
struct Listener {
    handle: SocketHandle,
    created: Instant,
}

struct DnsReply {
    data: Vec<u8>,
    meta: UdpMetadata,
}

/// State shared between one socket and its flow task.
struct ConnShared {
    to_tunnel: Mutex<Ring>,
    from_tunnel: Mutex<Ring>,
    closed: AtomicBool,
    app_closed: AtomicBool,
    flow_done: AtomicBool,
    /// Set when the LAN peer half-closed. It ends the LAN→tunnel copy only: the tunnel
    /// may still be returning the response.
    recv_done: AtomicBool,
    app_wake: Notify,
    /// Fired only when the connection is gone, so the tunnel half is not woken by every
    /// byte the stack moves.
    close_wake: Notify,
    stack_wake: Arc<Notify>,
}

impl ConnShared {
    fn new(buffer_bytes: usize, stack_wake: Arc<Notify>) -> Self {
        // Rings add latency, not window: the smoltcp socket buffers carry the window,
        // so a quarter-size ring keeps the per-connection memory bounded.
        let ring_bytes = (buffer_bytes / 8).max(1024);
        Self {
            to_tunnel: Mutex::new(Ring::new(ring_bytes)),
            from_tunnel: Mutex::new(Ring::new(ring_bytes)),
            closed: AtomicBool::new(false),
            app_closed: AtomicBool::new(false),
            flow_done: AtomicBool::new(false),
            recv_done: AtomicBool::new(false),
            app_wake: Notify::new(),
            close_wake: Notify::new(),
            stack_wake,
        }
    }

    /// Marks the connection as gone and wakes everyone waiting on it.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.app_wake.notify_waiters();
        self.close_wake.notify_waiters();
        self.stack_wake.notify_one();
    }
}

/// Application-side handle for one terminated TCP connection.
pub struct StackStream {
    shared: Arc<ConnShared>,
}

impl StackStream {
    /// Reads bytes received from the LAN side; returns 0 at end of stream.
    pub async fn read(&self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            let notified = self.shared.app_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut ring = self.shared.to_tunnel.lock().expect("ring");
                if !ring.is_empty() {
                    let n = ring.pop_into(out);
                    self.shared.stack_wake.notify_one();
                    return Ok(n);
                }
            }
            if self.shared.closed.load(Ordering::Acquire)
                || self.shared.recv_done.load(Ordering::Acquire)
            {
                return Ok(0);
            }
            notified.await;
        }
    }

    /// Writes bytes that must be sent back to the LAN side.
    pub async fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let mut offset = 0;
        while offset < data.len() {
            let notified = self.shared.app_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut ring = self.shared.from_tunnel.lock().expect("ring");
                offset += ring.push(&data[offset..]);
            }
            self.shared.stack_wake.notify_one();
            if offset == data.len() {
                return Ok(());
            }
            if self.shared.closed.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "socket closed"));
            }
            notified.await;
        }
        Ok(())
    }

    /// Marks the LAN side as finished; the stack sends FIN after draining.
    pub fn shutdown(&self) {
        self.shared.app_closed.store(true, Ordering::Release);
        self.shared.stack_wake.notify_one();
    }
}

impl Netstack {
    pub fn new(config: NetstackConfig, metrics: Arc<Metrics>) -> io::Result<Self> {
        let mut device = QueueDevice::new(config.mtu);
        let now = StackInstant::from_millis(0);
        let mut iface = Interface::new(Config::new(HardwareAddress::Ip), &mut device, now);
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(config.address, config.prefix_len))
                .expect("one stack address fits");
        });
        iface.set_any_ip(true);
        match config.address {
            IpAddress::Ipv4(v4) => {
                let o = v4.octets();
                let peer = smoltcp::wire::Ipv4Address::new(
                    o[0],
                    o[1],
                    o[2],
                    if o[3] == 2 { 1 } else { 2 },
                );
                iface
                    .routes_mut()
                    .add_default_ipv4_route(peer)
                    .map_err(|error| io::Error::other(format!("default v4 route: {error}")))?;
            }
            IpAddress::Ipv6(v6) => {
                let mut o = v6.octets();
                o[15] = if o[15] == 2 { 1 } else { 2 };
                let peer = smoltcp::wire::Ipv6Address::from_octets(o);
                iface
                    .routes_mut()
                    .add_default_ipv6_route(peer)
                    .map_err(|error| io::Error::other(format!("default v6 route: {error}")))?;
            }
        }
        let mut sockets = SocketSet::new(Vec::with_capacity(config.max_connections + 1));
        let udp_handle = {
            let rx =
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 64], vec![0; 64 * 1024]);
            let tx =
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 64], vec![0; 64 * 1024]);
            let mut socket = udp::Socket::new(rx, tx);
            socket
                .bind(DNS_PORT)
                .map_err(|error| io::Error::other(format!("bind dns: {error}")))?;
            Some(sockets.add(socket))
        };
        let (dns_tx, dns_rx) = mpsc::unbounded_channel();
        Ok(Self {
            iface,
            device,
            sockets,
            listeners: HashMap::new(),
            conns: Vec::new(),
            udp_handle,
            dns_rx,
            dns_tx,
            dns_permits: Arc::new(Semaphore::new(config.dns_inflight.max(1))),
            wake: Arc::new(Notify::new()),
            config,
            metrics,
        })
    }

    /// Runs until the packet source fails.
    pub async fn run(
        mut self,
        mut io: impl PacketIo,
        dispatcher: Arc<Dispatcher>,
        resolver: Arc<Resolver>,
    ) -> io::Result<()> {
        let start = Instant::now();
        let wake = self.wake.clone();
        let mut packet = vec![0u8; MAX_DATAGRAM];
        let mut datagram = vec![0u8; MAX_DATAGRAM];
        loop {
            tokio::select! {
                result = io.read_packet(&mut packet) => {
                    let n = result?;
                    if n > 0 {
                        self.metrics.packets_from_lan.fetch_add(1, Ordering::Relaxed);
                        self.preprocess(&packet[..n]);
                        let mut inbound = self.device.take(n);
                        inbound.copy_from_slice(&packet[..n]);
                        self.device.rx.push_back(inbound);
                    }
                }
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
                _ = wake.notified() => {}
            }
            let now = StackInstant::from_millis(
                i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX),
            );
            // Bytes the flow tasks pushed move into their sockets before the stack runs,
            // so a reply leaves on this poll instead of waiting for the next tick.
            self.accept(&dispatcher, &resolver);
            self.service_conns();
            self.iface.poll(now, &mut self.device, &mut self.sockets);
            while let Some(out) = self.device.tx.pop_front() {
                self.metrics.packets_to_lan.fetch_add(1, Ordering::Relaxed);
                io.write_packet(&out).await?;
                self.device.give_back(out);
            }
            self.service_dns(&mut datagram, &dispatcher, &resolver);
        }
    }

    /// Creates a listener for a new TCP SYN before the stack sees the packet.
    fn preprocess(&mut self, packet: &[u8]) {
        if let Some((port, true)) = sniff_tcp(packet) {
            self.metrics.syns_seen.fetch_add(1, Ordering::Relaxed);
            self.ensure_listener(port);
        }
    }

    fn ensure_listener(&mut self, port: u16) {
        if port == 0 {
            return;
        }
        let capacity = self.config.max_connections;
        // Every entry owns a socket and its preallocated buffers until `service_conns` reaps
        // it. A flow task that ended while its peer keeps the half-open socket alive set
        // `closed` early; counting only live tasks let those sockets pile up past the ceiling.
        let open = self.conns.len();
        let pending: usize = self.listeners.values().map(Vec::len).sum();
        if open + pending >= capacity {
            return;
        }
        let sockets = &mut self.sockets;
        let listeners = &mut self.listeners;
        let handles = listeners.entry(port).or_default();
        let listening = handles.iter().any(|listener| {
            sockets.get::<tcp::Socket>(listener.handle).state() == tcp::State::Listen
        });
        if listening {
            return;
        }
        let rx = tcp::SocketBuffer::new(vec![0; self.config.buffer_bytes]);
        let tx = tcp::SocketBuffer::new(vec![0; self.config.buffer_bytes]);
        let mut socket = tcp::Socket::new(rx, tx);
        socket.set_congestion_control(tcp::CongestionControl::Cubic);
        if socket.listen(port).is_err() {
            return;
        }
        let handle = sockets.add(socket);
        handles.push(Listener {
            handle,
            created: Instant::now(),
        });
    }

    /// Turns every listener that completed its handshake into a connection.
    fn accept(&mut self, dispatcher: &Arc<Dispatcher>, resolver: &Arc<Resolver>) {
        let sockets = &mut self.sockets;
        let listeners = &mut self.listeners;
        let mut established: Vec<(SocketHandle, IpEndpoint, Option<IpEndpoint>)> = Vec::new();
        let mut dead: Vec<SocketHandle> = Vec::new();
        for handles in listeners.values_mut() {
            handles.retain(|listener| {
                let handle = listener.handle;
                let socket = sockets.get::<tcp::Socket>(handle);
                match socket.state() {
                    // A SYN whose handshake never completes holds a socket and its two
                    // buffers forever, and `Conn` does not exist yet to reap it.
                    tcp::State::Listen | tcp::State::SynReceived => {
                        let alive = listener.created.elapsed() <= HANDSHAKE_TIMEOUT;
                        if !alive {
                            // Dropping the entry without removing the socket would leak it,
                            // and a leaked listener keeps winning the next SYN on its port.
                            dead.push(handle);
                        }
                        alive
                    }
                    // A socket can complete its handshake and receive payload+FIN in the same
                    // poll; it must still be promoted instead of discarded with its request.
                    tcp::State::Established
                    | tcp::State::CloseWait
                    | tcp::State::FinWait1
                    | tcp::State::FinWait2 => {
                        if let Some(local) = socket.local_endpoint() {
                            established.push((handle, local, socket.remote_endpoint()));
                        }
                        false
                    }
                    _ => {
                        dead.push(handle);
                        false
                    }
                }
            });
        }
        listeners.retain(|_, handles| !handles.is_empty());
        for handle in dead {
            sockets.remove(handle);
        }
        for (handle, local, remote) in established {
            let shared = Arc::new(ConnShared::new(self.config.buffer_bytes, self.wake.clone()));
            let target = Target::new(local.addr.to_string(), local.port);
            let domain = target
                .host
                .parse::<std::net::IpAddr>()
                .ok()
                .and_then(|address| resolver.domain_for(address));
            self.conns.push(Conn {
                handle,
                shared: shared.clone(),
                last_seen: Instant::now(),
                close_sent: false,
            });
            self.metrics
                .connections_active
                .fetch_add(1, Ordering::Relaxed);
            self.metrics
                .connections_total
                .fetch_add(1, Ordering::Relaxed);
            let dispatcher = dispatcher.clone();
            let resolver = resolver.clone();
            let metrics = self.metrics.clone();
            let dns = local.port == DNS_PORT;
            let src = remote.and_then(|endpoint| endpoint.addr.to_string().parse().ok());
            let src_port = remote.map(|endpoint| endpoint.port);
            let log_domain = domain.clone();
            tokio::spawn(async move {
                let stream = StackStream {
                    shared: shared.clone(),
                };
                let result = if dns {
                    tokio::time::timeout(
                        DNS_TCP_TIMEOUT,
                        serve_dns_tcp(stream, dispatcher, resolver, metrics.clone()),
                    )
                    .await
                    .unwrap_or(Ok(()))
                } else {
                    pump_flow(
                        stream,
                        dispatcher,
                        target,
                        domain,
                        src,
                        src_port,
                        metrics.clone(),
                    )
                    .await
                };
                if let Err(error) = result {
                    // A DNS-over-TCP peer that closes, or a stack clocking out an idle
                    // session, is normal traffic rather than a failed flow.
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
                    ) {
                        let note = log_domain
                            .as_deref()
                            .map(|h| format!(" ({h})"))
                            .unwrap_or_default();
                        let text = error.to_string();
                        let head: String = text.chars().take(48).collect();
                        crate::client_log::warn_throttled(
                            &format!("relay:{head}"),
                            std::time::Duration::from_secs(10),
                            format!("flow to {}{note} failed: {text}", local.addr),
                        );
                    }
                }
                shared.flow_done.store(true, Ordering::Release);
                shared.app_closed.store(true, Ordering::Release);
                shared.close();
                metrics.connections_active.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    /// Moves bytes between smoltcp sockets and their flow tasks.
    fn service_conns(&mut self) {
        let sockets = &mut self.sockets;
        let metrics = &self.metrics;
        let mut dead: Vec<usize> = Vec::new();
        for (index, conn) in self.conns.iter_mut().enumerate() {
            let socket = sockets.get_mut::<tcp::Socket>(conn.handle);
            let app_closed = conn.shared.app_closed.load(Ordering::Acquire);
            let flow_done = conn.shared.flow_done.load(Ordering::Acquire);
            if flow_done {
                // The flow task is gone (for example a REJECT decision). Drop queued LAN
                // bytes even when the socket can no longer receive, so TimeWait can be reaped.
                conn.shared.to_tunnel.lock().expect("ring").clear();
            }
            if socket.may_recv() {
                let mut chunk = [0u8; COPY_CHUNK];
                if flow_done {
                    // Drain and drop whatever the LAN peer still sends so the ring cannot
                    // keep the socket alive until the 300-second idle timeout.
                    loop {
                        match socket.recv_slice(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                } else {
                    loop {
                        let space = conn.shared.to_tunnel.lock().expect("ring").space();
                        if space == 0 {
                            break;
                        }
                        let cap = space.min(chunk.len());
                        match socket.recv_slice(&mut chunk[..cap]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                conn.shared
                                    .to_tunnel
                                    .lock()
                                    .expect("ring")
                                    .push(&chunk[..n]);
                                conn.last_seen = Instant::now();
                                metrics
                                    .bytes_from_lan
                                    .fetch_add(n as u64, Ordering::Relaxed);
                                conn.shared.app_wake.notify_waiters();
                            }
                        }
                    }
                }
            }
            if socket.may_send() {
                loop {
                    let sent = {
                        let ring = conn.shared.from_tunnel.lock().expect("ring");
                        if ring.is_empty() {
                            break;
                        }
                        socket.send_slice(ring.peek())
                    };
                    match sent {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            conn.shared.from_tunnel.lock().expect("ring").consume(n);
                            conn.last_seen = Instant::now();
                            metrics.bytes_to_lan.fetch_add(n as u64, Ordering::Relaxed);
                            conn.shared.app_wake.notify_waiters();
                        }
                    }
                }
            }
            if !socket.may_recv() && !conn.shared.recv_done.swap(true, Ordering::AcqRel) {
                // The peer sent FIN. A client that half-closes its request may still read
                // the response, so this ends the LAN→tunnel direction only; the socket and
                // its buffers are reaped by the state checks below.
                conn.shared.app_wake.notify_waiters();
            }
            let from_tunnel_empty = conn.shared.from_tunnel.lock().expect("ring").is_empty();
            if app_closed && !conn.close_sent && from_tunnel_empty {
                // FIN only after the last queued byte reached the socket; closing earlier
                // truncates the response by whatever the ring still held.
                socket.close();
                conn.close_sent = true;
            }
            let state = socket.state();
            let idle = conn.last_seen.elapsed() > TCP_IDLE_TIMEOUT;
            if idle && state != tcp::State::Closed {
                socket.abort();
            }
            // `Closed` is terminal in both directions, so waiting for the rings to drain
            // would keep the socket and its two buffers forever.
            let reap = state == tcp::State::Closed
                || idle
                || (state == tcp::State::TimeWait
                    && conn.shared.to_tunnel.lock().expect("ring").is_empty()
                    && from_tunnel_empty);
            if reap {
                conn.shared.close();
                dead.push(index);
            }
        }
        for index in dead.into_iter().rev() {
            let conn = self.conns.swap_remove(index);
            self.sockets.remove(conn.handle);
        }
    }

    /// Answers DNS datagrams and delivers replies queued by resolver tasks.
    fn service_dns(
        &mut self,
        datagram: &mut [u8],
        dispatcher: &Arc<Dispatcher>,
        resolver: &Arc<Resolver>,
    ) {
        let Some(handle) = self.udp_handle else {
            return;
        };
        let mut queries = Vec::new();
        {
            let socket = self.sockets.get_mut::<udp::Socket>(handle);
            while let Ok((n, meta)) = socket.recv_slice(datagram) {
                queries.push((datagram[..n].to_vec(), meta));
            }
        }
        for (query, meta) in queries {
            self.metrics.dns_queries.fetch_add(1, Ordering::Relaxed);
            // A cache hit is answered without a permit: holding the fast path behind fetches
            // that can take seconds is what turns a burst into dropped queries.
            if let Some(response) = resolver.cached(&query, crate::dns::UDP_LIMIT) {
                let _ = self.dns_tx.send(DnsReply {
                    data: response,
                    meta,
                });
                self.wake.notify_one();
                continue;
            }
            // Past the ceiling the datagram is dropped instead of spawning without bound:
            // the client retries, and one flood cannot grow this process's memory.
            let Ok(permit) = self.dns_permits.clone().try_acquire_owned() else {
                self.metrics.dns_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let resolver = resolver.clone();
            let dispatcher = dispatcher.clone();
            let tx = self.dns_tx.clone();
            let wake = self.wake.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Some(response) = resolver
                    .answer(&query, &dispatcher, crate::dns::UDP_LIMIT)
                    .await
                {
                    let _ = tx.send(DnsReply {
                        data: response,
                        meta,
                    });
                    wake.notify_one();
                }
            });
        }
        while let Ok(reply) = self.dns_rx.try_recv() {
            let delivered = {
                let socket = self.sockets.get_mut::<udp::Socket>(handle);
                let meta = UdpMetadata {
                    endpoint: reply.meta.endpoint,
                    local_address: reply.meta.local_address,
                    meta: reply.meta.meta,
                };
                socket.send_slice(&reply.data, meta).is_ok()
            };
            if !delivered {
                self.metrics.dns_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

async fn pump_flow(
    stream: StackStream,
    dispatcher: Arc<Dispatcher>,
    target: Target,
    domain: Option<String>,
    src: Option<std::net::IpAddr>,
    src_port: Option<u16>,
    metrics: Arc<Metrics>,
) -> io::Result<()> {
    let snapshot = dispatcher.snapshot();
    let decision = snapshot.decide_routed(&FlowContext {
        dest: target.host.parse().ok(),
        port: target.port,
        domain: domain.as_deref(),
        src,
        src_port,
        network: "tcp",
        inbound: "TUN",
        process: None,
    });
    if decision.target == ResolvedTarget::Reject {
        metrics.rejected_flows.fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }
    // Dial only once the LAN side sends something: a preconnected but idle socket
    // costs buffers, not a tunnel stream.
    let mut first = [0u8; COPY_CHUNK];
    let first_len = stream.read(&mut first).await?;
    if first_len == 0 {
        return Ok(());
    }
    let (dial_target, fallback_ip) = match (&decision.target, domain.as_deref()) {
        (ResolvedTarget::Direct, Some(host)) => (
            Target::new(host.to_owned(), target.port),
            target.host.parse::<std::net::IpAddr>().ok(),
        ),
        _ => (target, None),
    };
    let flow = match dispatcher
        .connect_routed_flow(&snapshot, &dial_target, &decision, fallback_ip)
        .await
    {
        Ok(flow) => flow,
        Err(error) => {
            let dest = format!("{}:{}", dial_target.host, dial_target.port);
            crate::dispatch::log_flow_failure(
                "TUN",
                &dest,
                domain.as_deref(),
                &snapshot,
                &decision,
                &error,
            );
            return Ok(());
        }
    };
    match decision.target {
        ResolvedTarget::Direct => metrics.direct_flows.fetch_add(1, Ordering::Relaxed),
        ResolvedTarget::Proxy | ResolvedTarget::Endpoint(_) => {
            metrics.proxy_flows.fetch_add(1, Ordering::Relaxed)
        }
        ResolvedTarget::Reject => 0,
    };
    let (mut flow_read, mut flow_write) = tokio::io::split(flow);
    flow_write.write_all(&first[..first_len]).await?;
    let up = async {
        let mut buf = [0u8; COPY_CHUNK];
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                flow_write.shutdown().await?;
                return Ok(());
            }
            flow_write.write_all(&buf[..n]).await?;
        }
    };
    let down = async {
        let mut buf = [0u8; COPY_CHUNK];
        loop {
            // Arm the wake-up before checking the flag: a socket torn down while this half
            // waits on the tunnel would otherwise never be noticed.
            let notified = stream.shared.close_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if stream.shared.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            tokio::select! {
                result = flow_read.read(&mut buf) => {
                    let n = result?;
                    if n == 0 {
                        stream.shutdown();
                        return Ok(());
                    }
                    stream.write_all(&buf[..n]).await?;
                    metrics.bytes_from_flow.fetch_add(n as u64, Ordering::Relaxed);
                }
                _ = &mut notified => {}
            }
        }
    };
    // Both halves run to completion: the client may legitimately half-close its request and
    // keep reading, and returning on the first finished half would discard the response.
    let (up, down) = tokio::join!(up, down);
    up.and(down)
}

/// Serves one length-prefixed DNS query over TCP without leaving the process.
async fn serve_dns_tcp(
    stream: StackStream,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<Resolver>,
    metrics: Arc<Metrics>,
) -> io::Result<()> {
    let mut length = [0u8; 2];
    read_exact(&stream, &mut length).await?;
    let size = usize::from(u16::from_be_bytes(length));
    if size == 0 || size > DNS_TCP_MAX {
        stream.shutdown();
        return Ok(());
    }
    let mut query = vec![0u8; size];
    read_exact(&stream, &mut query).await?;
    metrics.dns_queries.fetch_add(1, Ordering::Relaxed);
    let Some(response) = resolver
        .answer(&query, &dispatcher, crate::dns::STREAM_LIMIT)
        .await
    else {
        stream.shutdown();
        return Ok(());
    };
    let mut framed = Vec::with_capacity(response.len() + 2);
    framed.extend_from_slice(&(response.len() as u16).to_be_bytes());
    framed.extend_from_slice(&response);
    stream.write_all(&framed).await?;
    stream.shutdown();
    Ok(())
}

async fn read_exact(stream: &StackStream, out: &mut [u8]) -> io::Result<()> {
    let mut offset = 0;
    while offset < out.len() {
        let n = stream.read(&mut out[offset..]).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "dns tcp eof"));
        }
        offset += n;
    }
    Ok(())
}

/// Returns the destination port and whether the packet is a bare SYN.
fn sniff_tcp(packet: &[u8]) -> Option<(u16, bool)> {
    let version = packet.first()? >> 4;
    let (protocol, payload) = match version {
        4 => {
            let parsed = Ipv4Packet::new_checked(packet).ok()?;
            (parsed.next_header(), parsed.payload())
        }
        6 => {
            let parsed = Ipv6Packet::new_checked(packet).ok()?;
            (parsed.next_header(), parsed.payload())
        }
        _ => return None,
    };
    if protocol != IpProtocol::Tcp {
        return None;
    }
    let tcp = TcpPacket::new_checked(payload).ok()?;
    Some((tcp.dst_port(), tcp.syn() && !tcp.ack()))
}

/// Bounded byte ring; one instance per direction of one connection.
struct Ring {
    buf: Vec<u8>,
    head: usize,
    len: usize,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0; capacity.max(1)],
            head: 0,
            len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    fn space(&self) -> usize {
        self.buf.len() - self.len
    }

    fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.space());
        let mut written = 0;
        while written < n {
            let tail = (self.head + self.len) % self.buf.len();
            let chunk = (self.buf.len() - tail).min(n - written);
            self.buf[tail..tail + chunk].copy_from_slice(&data[written..written + chunk]);
            self.len += chunk;
            written += chunk;
        }
        n
    }

    /// Returns the contiguous run that starts at the read cursor.
    fn peek(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        let first = (self.buf.len() - self.head).min(self.len);
        &self.buf[self.head..self.head + first]
    }

    fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        self.head = (self.head + n) % self.buf.len();
        self.len -= n;
    }

    fn pop_into(&mut self, out: &mut [u8]) -> usize {
        let total = self.len.min(out.len());
        let first = (self.buf.len() - self.head).min(total);
        out[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let rest = total - first;
        if rest > 0 {
            out[first..total].copy_from_slice(&self.buf[..rest]);
        }
        self.consume(total);
        total
    }
}

struct QueueDevice {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
    /// Recycled datagram buffers. A flow moves MTU-sized segments at line rate, so the
    /// allocator would otherwise serve one block per packet in each direction.
    free: Vec<Vec<u8>>,
    mtu: usize,
}

impl QueueDevice {
    fn new(mtu: usize) -> Self {
        Self {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            free: Vec::new(),
            mtu,
        }
    }

    /// Takes a recycled buffer sized to `len`.
    fn take(&mut self, len: usize) -> Vec<u8> {
        let mut buffer = self.free.pop().unwrap_or_default();
        buffer.clear();
        buffer.resize(len, 0);
        buffer
    }

    /// Returns a buffer to the pool. The cap bounds idle memory when a burst is followed
    /// by silence; anything beyond it is simply dropped.
    fn give_back(&mut self, buffer: Vec<u8>) {
        const FREE_BUFFERS: usize = 32;
        if self.free.len() < FREE_BUFFERS {
            self.free.push(buffer);
        }
    }
}

impl Device for QueueDevice {
    type RxToken<'a> = QueueRxToken;
    type TxToken<'a> = QueueTxToken<'a>;

    fn receive(
        &mut self,
        _timestamp: StackInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.rx.pop_front()?;
        Some((
            QueueRxToken(packet),
            QueueTxToken {
                tx: &mut self.tx,
                free: &mut self.free,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: StackInstant) -> Option<Self::TxToken<'_>> {
        Some(QueueTxToken {
            tx: &mut self.tx,
            free: &mut self.free,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        // One poll may emit every segment the stack has ready: the bridge polls once
        // per inbound packet or timer tick, so a single-packet burst caps a download
        // at one segment per acknowledgement.
        caps.max_burst_size = None;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

struct QueueRxToken(Vec<u8>);

impl RxToken for QueueRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct QueueTxToken<'a> {
    tx: &'a mut VecDeque<Vec<u8>>,
    free: &'a mut Vec<Vec<u8>>,
}

impl TxToken for QueueTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buffer = self.free.pop().unwrap_or_default();
        buffer.clear();
        buffer.resize(len, 0);
        let result = f(&mut buffer);
        self.tx.push_back(buffer);
        result
    }
}

#[cfg(test)]
#[path = "netstack_tests.rs"]
mod tests;
