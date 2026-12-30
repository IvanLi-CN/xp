//! Userspace `smoltcp` TCP dialer routed directly through `SingleTunDemux`.
//!
//! Android `VpnService` calls `addDisallowedApplication(packageName)` to prevent outbound proxy
//! loops, which also exempts the app's own `local_proxy` from `tun0`. When proxy-aware apps
//! (e.g. Chrome via `setHttpProxy`) connect to a mounted Virtual LAN CIDR, `SmoltcpVlanDialer`
//! synthesizes the client TCP handshake directly into `SingleTunDemux` instead of opening an
//! OS socket on the physical network.

use crate::vlan::demux::{DIALER_STACK_IPV4, DIALER_STACK_IPV6, DialerDemuxLink, DialerFlowKey};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as StackInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address, Ipv6Address};
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use xp_transport::Flow;

const DIALER_MTU: usize = 1380;
const TCP_BUF_BYTES: usize = 64 * 1024;
const DUPLEX_BUF_BYTES: usize = 64 * 1024;
const POLL_TICK: Duration = Duration::from_millis(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PORT_START: u16 = 61000;
const PORT_COUNT: u16 = 4536;

/// Trait plugged into `local_proxy.rs` for direct Virtual LAN TCP dialing.
pub trait VlanDirectDialer: Send + Sync {
    fn handles_ip(&self, ip: IpAddr) -> bool;
    fn connect(
        &self,
        addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<Flow>> + Send + '_>>;
}

struct ConnectCmd {
    remote: SocketAddr,
    local_port: u16,
    stream: DuplexStream,
    ready_tx: oneshot::Sender<io::Result<()>>,
}

struct DialerDevice {
    mtu: usize,
    rx_queue: VecDeque<Vec<u8>>,
    link: DialerDemuxLink,
}

impl Device for DialerDevice {
    type RxToken<'a>
        = DialerRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = DialerTxToken<'a>
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: StackInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.rx_queue.pop_front()?;
        Some((DialerRxToken(packet), DialerTxToken(&self.link)))
    }

    fn transmit(&mut self, _timestamp: StackInstant) -> Option<Self::TxToken<'_>> {
        Some(DialerTxToken(&self.link))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

struct DialerRxToken(Vec<u8>);

impl RxToken for DialerRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct DialerTxToken<'a>(&'a DialerDemuxLink);

impl TxToken for DialerTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        self.0.try_send_outbound(buf);
        res
    }
}

struct ActiveFlow {
    handle: SocketHandle,
    key: DialerFlowKey,
    stream: DuplexStream,
    ready_tx: Option<oneshot::Sender<io::Result<()>>>,
    pending_write: Vec<u8>,
    write_pos: usize,
    pending_send: Vec<u8>,
    send_pos: usize,
    app_eof: bool,
    peer_eof_sent: bool,
    started: Instant,
}

/// Process-local userspace TCP stack bound to a `SingleTunDemux`.
pub struct SmoltcpVlanDialer {
    link: DialerDemuxLink,
    cmd_tx: mpsc::Sender<ConnectCmd>,
    next_port: AtomicU16,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl SmoltcpVlanDialer {
    pub fn spawn(link: DialerDemuxLink, inbound_rx: mpsc::Receiver<Vec<u8>>) -> Arc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let task_link = link.clone();
        let task = tokio::spawn(run_stack(task_link, inbound_rx, cmd_rx));
        Arc::new(Self {
            link,
            cmd_tx,
            next_port: AtomicU16::new(0),
            task: Mutex::new(Some(task)),
        })
    }

    pub fn shutdown(&self) {
        if let Some(task) = self.task.lock().expect("vlan dialer task").take() {
            task.abort();
        }
    }

    fn alloc_port(&self) -> u16 {
        let offset = self.next_port.fetch_add(1, Ordering::Relaxed) % PORT_COUNT;
        PORT_START + offset
    }
}

impl Drop for SmoltcpVlanDialer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl VlanDirectDialer for SmoltcpVlanDialer {
    fn handles_ip(&self, ip: IpAddr) -> bool {
        self.link.handles_ip(ip)
    }

    fn connect(
        &self,
        addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<Flow>> + Send + '_>> {
        Box::pin(async move {
            let canonical_ip = match addr.ip() {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(addr.ip()),
                IpAddr::V4(_) => addr.ip(),
            };
            let remote = SocketAddr::new(canonical_ip, addr.port());
            let local_port = self.alloc_port();
            let (app_stream, stack_stream) = tokio::io::duplex(DUPLEX_BUF_BYTES);
            let (ready_tx, ready_rx) = oneshot::channel();
            self.cmd_tx
                .send(ConnectCmd {
                    remote,
                    local_port,
                    stream: stack_stream,
                    ready_tx,
                })
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "vlan dialer stopped"))?;
            match tokio::time::timeout(CONNECT_TIMEOUT, ready_rx).await {
                Ok(Ok(Ok(()))) => Ok(Box::new(app_stream) as Flow),
                Ok(Ok(Err(err))) => Err(err),
                Ok(Err(_)) => Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "vlan dialer closed before handshake",
                )),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "vlan TCP connect timed out",
                )),
            }
        })
    }
}

async fn run_stack(
    link: DialerDemuxLink,
    mut inbound_rx: mpsc::Receiver<Vec<u8>>,
    mut cmd_rx: mpsc::Receiver<ConnectCmd>,
) {
    let origin = Instant::now();
    let mut device = DialerDevice {
        mtu: DIALER_MTU,
        rx_queue: VecDeque::new(),
        link: link.clone(),
    };
    let mut iface = Interface::new(
        Config::new(HardwareAddress::Ip),
        &mut device,
        StackInstant::from_millis(0),
    );
    iface.update_ip_addrs(|addrs| {
        addrs
            .push(IpCidr::new(
                IpAddress::Ipv4(Ipv4Address::from_octets(DIALER_STACK_IPV4.octets())),
                32,
            ))
            .expect("v4 dialer addr");
        addrs
            .push(IpCidr::new(
                IpAddress::Ipv6(Ipv6Address::from_octets(DIALER_STACK_IPV6.octets())),
                128,
            ))
            .expect("v6 dialer addr");
    });
    let _ = iface
        .routes_mut()
        .add_default_ipv4_route(Ipv4Address::new(198, 18, 255, 253));
    let _ = iface
        .routes_mut()
        .add_default_ipv6_route(Ipv6Address::new(0xfd00, 0x5850, 0xffff, 0, 0, 0, 0, 1));

    let mut sockets = SocketSet::new(Vec::new());
    let mut flows: Vec<ActiveFlow> = Vec::new();
    let mut tick = tokio::time::interval(POLL_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut scratch = [0u8; 4096];

    loop {
        tokio::select! {
            maybe_pkt = inbound_rx.recv() => {
                let Some(pkt) = maybe_pkt else { break; };
                device.rx_queue.push_back(pkt);
                while let Ok(more) = inbound_rx.try_recv() {
                    device.rx_queue.push_back(more);
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else { break; };
                open_flow(&mut iface, &mut sockets, &link, &mut flows, cmd);
            }
            _ = tick.tick() => {}
        }

        let now = stack_now(origin);
        iface.poll(now, &mut device, &mut sockets);
        pump_flows(&mut sockets, &link, &mut flows, &mut scratch);
        iface.poll(stack_now(origin), &mut device, &mut sockets);
    }

    for flow in flows.drain(..) {
        link.unregister_flow(&flow.key);
    }
}

fn open_flow(
    iface: &mut Interface,
    sockets: &mut SocketSet<'_>,
    link: &DialerDemuxLink,
    flows: &mut Vec<ActiveFlow>,
    cmd: ConnectCmd,
) {
    let key: DialerFlowKey = (cmd.remote.ip(), cmd.remote.port(), cmd.local_port);
    let rx = tcp::SocketBuffer::new(vec![0u8; TCP_BUF_BYTES]);
    let tx = tcp::SocketBuffer::new(vec![0u8; TCP_BUF_BYTES]);
    let mut sock = tcp::Socket::new(rx, tx);
    let endpoint = match cmd.remote.ip() {
        IpAddr::V4(v4) => IpEndpoint::new(
            IpAddress::Ipv4(Ipv4Address::from_octets(v4.octets())),
            cmd.remote.port(),
        ),
        IpAddr::V6(v6) => IpEndpoint::new(
            IpAddress::Ipv6(Ipv6Address::from_octets(v6.octets())),
            cmd.remote.port(),
        ),
    };
    if let Err(err) = sock.connect(iface.context(), endpoint, cmd.local_port) {
        let _ = cmd
            .ready_tx
            .send(Err(io::Error::other(format!("smoltcp connect: {err}"))));
        return;
    }
    link.register_flow(key);
    let handle = sockets.add(sock);
    flows.push(ActiveFlow {
        handle,
        key,
        stream: cmd.stream,
        ready_tx: Some(cmd.ready_tx),
        pending_write: Vec::new(),
        write_pos: 0,
        pending_send: Vec::new(),
        send_pos: 0,
        app_eof: false,
        peer_eof_sent: false,
        started: Instant::now(),
    });
}

fn pump_flows(
    sockets: &mut SocketSet<'_>,
    link: &DialerDemuxLink,
    flows: &mut Vec<ActiveFlow>,
    scratch: &mut [u8],
) {
    let mut i = 0;
    while i < flows.len() {
        let mut remove = false;
        {
            let flow = &mut flows[i];
            let sock = sockets.get_mut::<tcp::Socket>(flow.handle);
            let state = sock.state();
            if let Some(ready_tx) = flow.ready_tx.as_ref() {
                if ready_tx.is_closed() {
                    sock.abort();
                    remove = true;
                } else if matches!(state, tcp::State::Established | tcp::State::CloseWait) {
                    if let Some(tx) = flow.ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                } else if state == tcp::State::Closed || flow.started.elapsed() >= CONNECT_TIMEOUT {
                    if let Some(tx) = flow.ready_tx.take() {
                        let _ = tx.send(Err(io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            "vlan peer refused or reset connection",
                        )));
                    }
                    remove = true;
                }
            }

            if !remove && flow.ready_tx.is_none() {
                // Drain app -> smoltcp.
                if flow.send_pos < flow.pending_send.len()
                    && sock.can_send()
                    && let Ok(sent) = sock.send_slice(&flow.pending_send[flow.send_pos..])
                {
                    flow.send_pos += sent;
                    if flow.send_pos >= flow.pending_send.len() {
                        flow.pending_send.clear();
                        flow.send_pos = 0;
                    }
                }
                while !flow.app_eof && flow.pending_send.is_empty() && sock.can_send() {
                    let mut rb = ReadBuf::new(scratch);
                    let mut cx = Context::from_waker(Waker::noop());
                    match Pin::new(&mut flow.stream).poll_read(&mut cx, &mut rb) {
                        Poll::Ready(Ok(())) if rb.filled().is_empty() => {
                            flow.app_eof = true;
                            sock.close();
                            break;
                        }
                        Poll::Ready(Ok(())) => {
                            let data = rb.filled();
                            match sock.send_slice(data) {
                                Ok(sent) if sent < data.len() => {
                                    flow.pending_send.extend_from_slice(&data[sent..]);
                                    flow.send_pos = 0;
                                    break;
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    remove = true;
                                    break;
                                }
                            }
                        }
                        Poll::Pending => break,
                        Poll::Ready(Err(_)) => {
                            flow.app_eof = true;
                            sock.close();
                            break;
                        }
                    }
                }
                if flow.app_eof && flow.pending_send.is_empty() && sock.is_open() {
                    sock.close();
                }

                // Drain smoltcp -> app.
                if flow.write_pos < flow.pending_write.len() {
                    let mut cx = Context::from_waker(Waker::noop());
                    match Pin::new(&mut flow.stream)
                        .poll_write(&mut cx, &flow.pending_write[flow.write_pos..])
                    {
                        Poll::Ready(Ok(n)) => {
                            flow.write_pos += n;
                            if flow.write_pos >= flow.pending_write.len() {
                                flow.pending_write.clear();
                                flow.write_pos = 0;
                            }
                        }
                        Poll::Pending => {}
                        Poll::Ready(Err(_)) => {
                            sock.abort();
                            remove = true;
                        }
                    }
                }
                while !remove && flow.pending_write.is_empty() && sock.can_recv() {
                    let Ok(n) = sock.recv_slice(scratch) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let mut cx = Context::from_waker(Waker::noop());
                    match Pin::new(&mut flow.stream).poll_write(&mut cx, &scratch[..n]) {
                        Poll::Ready(Ok(written)) if written < n => {
                            flow.pending_write.extend_from_slice(&scratch[written..n]);
                            flow.write_pos = 0;
                            break;
                        }
                        Poll::Ready(Ok(_)) => {}
                        Poll::Pending => {
                            flow.pending_write.extend_from_slice(&scratch[..n]);
                            flow.write_pos = 0;
                            break;
                        }
                        Poll::Ready(Err(_)) => {
                            sock.abort();
                            remove = true;
                            break;
                        }
                    }
                }
                if !remove
                    && !flow.peer_eof_sent
                    && !sock.may_recv()
                    && !sock.can_recv()
                    && flow.pending_write.is_empty()
                {
                    let mut cx = Context::from_waker(Waker::noop());
                    match Pin::new(&mut flow.stream).poll_shutdown(&mut cx) {
                        Poll::Ready(Ok(())) | Poll::Ready(Err(_)) => {
                            flow.peer_eof_sent = true;
                        }
                        Poll::Pending => {}
                    }
                }
                if !sock.is_active() && !sock.can_recv() && flow.pending_write.is_empty() {
                    remove = true;
                }
            }
        }
        if remove {
            let flow = flows.swap_remove(i);
            sockets.remove(flow.handle);
            link.unregister_flow(&flow.key);
            // Spawn graceful shutdown so the duplex writer sees clean EOF.
            let mut s = flow.stream;
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = s.shutdown().await;
            });
        } else {
            i += 1;
        }
    }
}

fn stack_now(origin: Instant) -> StackInstant {
    let millis = origin.elapsed().as_millis().min(i64::MAX as u128) as i64;
    StackInstant::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet_io::memory;
    use crate::vlan::demux::{DEFAULT_TUN_IPV4, DemuxRoute, SingleTunDemux};
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn smoltcp_dialer_completes_tcp_http_exchange_through_demux() {
        let (_host_tun, stack_tun) = memory::pair();
        let (demux, _proxy_io) = SingleTunDemux::spawn(stack_tun, DEFAULT_TUN_IPV4, None);
        let (mut vlan_io, vlan_tx) = demux.create_vlan_io("demo");
        demux.update_routes(vec![DemuxRoute {
            cidr: "100.64.99.0/24".parse().unwrap(),
            vlan_id: "demo".into(),
            virtual_ipv4: Some(Ipv4Addr::new(100, 64, 99, 3)),
            virtual_ipv6: None,
            tx: vlan_tx,
        }]);
        let inbound_rx = demux.take_dialer_inbound_rx().expect("dialer rx");
        let dialer = SmoltcpVlanDialer::spawn(demux.dialer_link(), inbound_rx);

        // Minimal peer smoltcp HTTP server at 100.64.99.2:8080 connected over `vlan_io`.
        let server_task = tokio::spawn(async move {
            struct PipeDev(VecDeque<Vec<u8>>, Vec<Vec<u8>>);
            struct Rx(Vec<u8>);
            struct Tx<'a>(&'a mut Vec<Vec<u8>>);
            impl RxToken for Rx {
                fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
                    f(&self.0)
                }
            }
            impl TxToken for Tx<'_> {
                fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
                    let mut b = vec![0u8; len];
                    let r = f(&mut b);
                    self.0.push(b);
                    r
                }
            }
            impl Device for PipeDev {
                type RxToken<'a> = Rx;
                type TxToken<'a> = Tx<'a>;
                fn receive(&mut self, _: StackInstant) -> Option<(Rx, Tx<'_>)> {
                    Some((Rx(self.0.pop_front()?), Tx(&mut self.1)))
                }
                fn transmit(&mut self, _: StackInstant) -> Option<Tx<'_>> {
                    Some(Tx(&mut self.1))
                }
                fn capabilities(&self) -> DeviceCapabilities {
                    let mut c = DeviceCapabilities::default();
                    c.medium = Medium::Ip;
                    c.max_transmission_unit = 1380;
                    c
                }
            }
            let origin = Instant::now();
            let mut dev = PipeDev(VecDeque::new(), Vec::new());
            let mut iface = Interface::new(
                Config::new(HardwareAddress::Ip),
                &mut dev,
                StackInstant::from_millis(0),
            );
            iface.update_ip_addrs(|a| {
                a.push(IpCidr::new(IpAddress::v4(100, 64, 99, 2), 24))
                    .unwrap();
            });
            let mut sockets = SocketSet::new(Vec::new());
            let mut sock = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0u8; 8192]),
                tcp::SocketBuffer::new(vec![0u8; 8192]),
            );
            sock.listen(8080).unwrap();
            let handle = sockets.add(sock);
            let mut buf = [0u8; 2048];
            let mut req_seen = false;
            let mut replied = false;
            loop {
                tokio::select! {
                    r = crate::packet_io::PacketIo::read_packet(&mut vlan_io, &mut buf) => {
                        let Ok(n) = r else { break; };
                        // Assert SingleTunDemux rewrote src to 100.64.99.3 (RPF pass).
                        assert_eq!(&buf[12..16], &[100, 64, 99, 3]);
                        dev.0.push_back(buf[..n].to_vec());
                    }
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
                iface.poll(stack_now(origin), &mut dev, &mut sockets);
                let s = sockets.get_mut::<tcp::Socket>(handle);
                if s.can_recv() {
                    let mut r = [0u8; 256];
                    if let Ok(n) = s.recv_slice(&mut r)
                        && r[..n].starts_with(b"GET /demo")
                    {
                        req_seen = true;
                    }
                }
                if req_seen && !replied && s.can_send() {
                    let _ = s.send_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong");
                    s.close();
                    replied = true;
                }
                iface.poll(stack_now(origin), &mut dev, &mut sockets);
                for out in dev.1.drain(..) {
                    let _ = crate::packet_io::PacketIo::write_packet(&mut vlan_io, &out).await;
                }
                if replied && !sockets.get::<tcp::Socket>(handle).is_active() {
                    break;
                }
            }
        });

        let mut stream = dialer
            .connect("100.64.99.2:8080".parse().unwrap())
            .await
            .expect("smoltcp connect");
        stream
            .write_all(b"GET /demo HTTP/1.1\r\nHost: 100.64.99.2\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut resp))
            .await
            .expect("http response EOF timed out")
            .unwrap();
        assert!(String::from_utf8_lossy(&resp).ends_with("pong"), "{resp:?}");

        dialer.shutdown();
        demux.shutdown();
        server_task.abort();
    }
}
