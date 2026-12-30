//! Single-TUN L3 demultiplexer with stateless address and checksum translation.
//!
//! Android `VpnService` exposes exactly one `tun0` descriptor per process. `SingleTunDemux`
//! multiplexes `ClientRuntime`'s `smoltcp` proxy stack alongside any number of active
//! `VlanRouter` instances and an optional in-process `SmoltcpVlanDialer` over that single
//! descriptor, rewriting `tun_local_ip <-> vlan.virtual_ip` (and `dialer_ip <-> vlan.virtual_ip`)
//! so every Virtual LAN packet satisfies Hub reverse-path filtering without RPF drops.

use crate::packet_io::PacketIo;
use crate::vlan::icmp::internet_checksum;
use arc_swap::ArcSwap;
pub use ipnet::IpNet;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Default Android `VpnService` point-to-point IPv4 address (`10.0.0.2/30`).
pub const DEFAULT_TUN_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
/// Default Android `VpnService` point-to-point IPv6 address (`fd00:5850::2/126`).
pub const DEFAULT_TUN_IPV6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x5850, 0, 0, 0, 0, 0, 2);
/// Synthetic source IPv4 owned by the in-process `SmoltcpVlanDialer`.
pub const DIALER_STACK_IPV4: Ipv4Addr = Ipv4Addr::new(198, 18, 255, 254);
/// Synthetic source IPv6 owned by the in-process `SmoltcpVlanDialer`.
pub const DIALER_STACK_IPV6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x5850, 0xffff, 0, 0, 0, 0, 2);

const CHANNEL_CAP: usize = 256;
const TUN_BUF_LEN: usize = 4096;
const PROTO_ICMPV4: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const PROTO_ICMPV6: u8 = 58;

/// Active TCP flow tuple owned by `SmoltcpVlanDialer`: `(remote_ip, remote_port, local_port)`.
pub type DialerFlowKey = (IpAddr, u16, u16);

/// One mounted CIDR entry routing matching packets to a single Virtual LAN `PacketIo`.
#[derive(Clone)]
pub struct DemuxRoute {
    pub cidr: IpNet,
    pub vlan_id: String,
    pub virtual_ipv4: Option<Ipv4Addr>,
    pub virtual_ipv6: Option<Ipv6Addr>,
    pub tx: mpsc::Sender<Vec<u8>>,
}

/// Atomic routing snapshot evaluated per packet on the demux pump.
#[derive(Clone, Default)]
pub struct DemuxTable {
    pub tun_v4: Option<Ipv4Addr>,
    pub tun_v6: Option<Ipv6Addr>,
    pub routes: Vec<DemuxRoute>,
}

impl DemuxTable {
    /// Returns the longest-prefix match for `dst`, if any route covers it.
    pub fn match_dst(&self, dst: IpAddr) -> Option<&DemuxRoute> {
        self.routes.iter().find(|r| r.cidr.contains(&dst))
    }

    pub fn handles_ip(&self, ip: IpAddr) -> bool {
        let canonical = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            IpAddr::V4(_) => ip,
        };
        self.match_dst(canonical).is_some()
    }
}

/// Bounded in-process `PacketIo` endpoint backed by Tokio `mpsc` channels.
pub struct ChannelPacketIo {
    rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<Vec<u8>>,
}

impl ChannelPacketIo {
    pub fn new(rx: mpsc::Receiver<Vec<u8>>, tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self { rx, tx }
    }

    pub fn pair(capacity: usize) -> (Self, Self) {
        let (a_tx, a_rx) = mpsc::channel(capacity);
        let (b_tx, b_rx) = mpsc::channel(capacity);
        (Self::new(a_rx, b_tx), Self::new(b_rx, a_tx))
    }
}

impl PacketIo for ChannelPacketIo {
    async fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let packet = self
            .rx
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "demux channel closed"))?;
        if packet.len() > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "packet larger than buffer",
            ));
        }
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        self.tx
            .send(packet.to_vec())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "demux channel closed"))
    }
}

/// Per-VLAN `PacketIo` tagging inbound packets with `vlan_id` into the shared demux pump.
pub struct TaggedVlanPacketIo {
    vlan_id: String,
    rx: mpsc::Receiver<Vec<u8>>,
    inbound_tx: mpsc::Sender<(String, Vec<u8>)>,
}

impl PacketIo for TaggedVlanPacketIo {
    async fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let packet = self
            .rx
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "vlan demux closed"))?;
        if packet.len() > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "packet larger than buffer",
            ));
        }
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }

    async fn write_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        self.inbound_tx
            .send((self.vlan_id.clone(), packet.to_vec()))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "vlan demux closed"))
    }
}

/// Shared non-owning handle handed to `SmoltcpVlanDialer` (avoids `Arc` cycles).
#[derive(Clone)]
pub struct DialerDemuxLink {
    table: Arc<ArcSwap<DemuxTable>>,
    flows: Arc<Mutex<HashSet<DialerFlowKey>>>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
}

impl DialerDemuxLink {
    pub fn handles_ip(&self, ip: IpAddr) -> bool {
        self.table.load().handles_ip(ip)
    }

    pub fn register_flow(&self, key: DialerFlowKey) {
        self.flows.lock().expect("dialer flows").insert(key);
    }

    pub fn unregister_flow(&self, key: &DialerFlowKey) {
        self.flows.lock().expect("dialer flows").remove(key);
    }

    pub fn try_send_outbound(&self, packet: Vec<u8>) {
        let _ = self.outbound_tx.try_send(packet);
    }
}

/// Coordinates one underlying `PacketIo` (`tun0`) across proxy `smoltcp` and Virtual LANs.
pub struct SingleTunDemux {
    table: Arc<ArcSwap<DemuxTable>>,
    flows: Arc<Mutex<HashSet<DialerFlowKey>>>,
    tun_v4: Ipv4Addr,
    tun_v6: Option<Ipv6Addr>,
    vlan_inbound_tx: mpsc::Sender<(String, Vec<u8>)>,
    dialer_outbound_tx: mpsc::Sender<Vec<u8>>,
    dialer_inbound_rx: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    pump: Mutex<Option<JoinHandle<()>>>,
}

impl SingleTunDemux {
    /// Spawns the demux pump over `tun` and returns `(demux, proxy_packet_io)`.
    pub fn spawn<P>(
        tun: P,
        tun_v4: Ipv4Addr,
        tun_v6: Option<Ipv6Addr>,
    ) -> (Arc<Self>, ChannelPacketIo)
    where
        P: PacketIo + Send + 'static,
    {
        let table = Arc::new(ArcSwap::from_pointee(DemuxTable {
            tun_v4: Some(tun_v4),
            tun_v6,
            routes: Vec::new(),
        }));
        let flows = Arc::new(Mutex::new(HashSet::new()));
        let (proxy_out_tx, proxy_out_rx) = mpsc::channel(CHANNEL_CAP);
        let (proxy_in_tx, proxy_in_rx) = mpsc::channel(CHANNEL_CAP);
        let (vlan_in_tx, vlan_in_rx) = mpsc::channel(CHANNEL_CAP * 2);
        let (dialer_out_tx, dialer_out_rx) = mpsc::channel(CHANNEL_CAP);
        let (dialer_in_tx, dialer_in_rx) = mpsc::channel(CHANNEL_CAP);

        let pump = tokio::spawn(run_pump(
            tun,
            Arc::clone(&table),
            Arc::clone(&flows),
            tun_v4,
            tun_v6,
            proxy_out_tx,
            proxy_in_rx,
            vlan_in_rx,
            dialer_out_rx,
            dialer_in_tx,
        ));

        let demux = Arc::new(Self {
            table,
            flows,
            tun_v4,
            tun_v6,
            vlan_inbound_tx: vlan_in_tx,
            dialer_outbound_tx: dialer_out_tx,
            dialer_inbound_rx: Mutex::new(Some(dialer_in_rx)),
            pump: Mutex::new(Some(pump)),
        });
        (demux, ChannelPacketIo::new(proxy_out_rx, proxy_in_tx))
    }

    /// Creates a new tagged `PacketIo` endpoint for `vlan_id` plus its outbound route sender.
    pub fn create_vlan_io(&self, vlan_id: &str) -> (TaggedVlanPacketIo, mpsc::Sender<Vec<u8>>) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAP);
        let io = TaggedVlanPacketIo {
            vlan_id: vlan_id.to_owned(),
            rx,
            inbound_tx: self.vlan_inbound_tx.clone(),
        };
        (io, tx)
    }

    /// Atomically replaces the active route table, sorting by longest prefix first.
    pub fn update_routes(&self, mut routes: Vec<DemuxRoute>) {
        routes.sort_by(|a, b| {
            b.cidr
                .prefix_len()
                .cmp(&a.cidr.prefix_len())
                .then_with(|| a.vlan_id.cmp(&b.vlan_id))
        });
        self.table.store(Arc::new(DemuxTable {
            tun_v4: Some(self.tun_v4),
            tun_v6: self.tun_v6,
            routes,
        }));
    }

    pub fn dialer_link(&self) -> DialerDemuxLink {
        DialerDemuxLink {
            table: Arc::clone(&self.table),
            flows: Arc::clone(&self.flows),
            outbound_tx: self.dialer_outbound_tx.clone(),
        }
    }

    pub fn take_dialer_inbound_rx(&self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.dialer_inbound_rx.lock().expect("dialer rx").take()
    }

    pub fn handles_ip(&self, ip: IpAddr) -> bool {
        self.table.load().handles_ip(ip)
    }

    pub fn shutdown(&self) {
        if let Some(handle) = self.pump.lock().expect("demux pump").take() {
            handle.abort();
        }
        self.update_routes(Vec::new());
        self.flows.lock().expect("dialer flows").clear();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_pump<P: PacketIo + Send + 'static>(
    mut tun: P,
    table: Arc<ArcSwap<DemuxTable>>,
    flows: Arc<Mutex<HashSet<DialerFlowKey>>>,
    tun_v4: Ipv4Addr,
    tun_v6: Option<Ipv6Addr>,
    proxy_out_tx: mpsc::Sender<Vec<u8>>,
    mut proxy_in_rx: mpsc::Receiver<Vec<u8>>,
    mut vlan_in_rx: mpsc::Receiver<(String, Vec<u8>)>,
    mut dialer_out_rx: mpsc::Receiver<Vec<u8>>,
    dialer_in_tx: mpsc::Sender<Vec<u8>>,
) {
    let mut buf = vec![0u8; TUN_BUF_LEN];
    loop {
        tokio::select! {
            read = tun.read_packet(&mut buf) => {
                let Ok(n) = read else {
                    break;
                };
                if n == 0 {
                    continue;
                }
                let mut pkt = buf[..n].to_vec();
                if let Some((_src, dst)) = parse_ip_addrs(&pkt) {
                    let snap = table.load();
                    if let Some(route) = snap.match_dst(dst) {
                        if rewrite_src_for_vlan(&mut pkt, route) {
                            let _ = route.tx.try_send(pkt);
                        }
                        continue;
                    }
                }
                let _ = proxy_out_tx.try_send(pkt);
            }
            Some(pkt) = proxy_in_rx.recv() => {
                if tun.write_packet(&pkt).await.is_err() {
                    break;
                }
            }
            Some(mut pkt) = dialer_out_rx.recv() => {
                if let Some((_src, dst)) = parse_ip_addrs(&pkt) {
                    let snap = table.load();
                    if let Some(route) = snap.match_dst(dst)
                        && rewrite_src_for_vlan(&mut pkt, route)
                    {
                        let _ = route.tx.try_send(pkt);
                    }
                }
            }
            Some((vlan_id, mut pkt)) = vlan_in_rx.recv() => {
                let Some((src, dst)) = parse_ip_addrs(&pkt) else {
                    continue;
                };
                let is_dialer = tcp_ports(&pkt).is_some_and(|(sport, dport)| {
                    flows.lock().expect("dialer flows").contains(&(src, sport, dport))
                });
                if is_dialer {
                    let ok = match dst {
                        IpAddr::V4(_) => rewrite_ipv4_addr(&mut pkt, DIALER_STACK_IPV4, false),
                        IpAddr::V6(_) => rewrite_ipv6_addr(&mut pkt, DIALER_STACK_IPV6, false),
                    };
                    if ok {
                        let _ = dialer_in_tx.try_send(pkt);
                    }
                    continue;
                }
                let snap = table.load();
                let Some(route) = snap.routes.iter().find(|r| r.vlan_id == vlan_id) else {
                    continue;
                };
                let rewritten = match dst {
                    IpAddr::V4(v4) if route.virtual_ipv4 == Some(v4) => {
                        rewrite_ipv4_addr(&mut pkt, tun_v4, false)
                    }
                    IpAddr::V6(v6) if route.virtual_ipv6 == Some(v6) => match tun_v6 {
                        Some(target) => rewrite_ipv6_addr(&mut pkt, target, false),
                        None => false,
                    },
                    _ => false,
                };
                if rewritten && tun.write_packet(&pkt).await.is_err() {
                    break;
                }
            }
        }
    }
}

fn rewrite_src_for_vlan(pkt: &mut [u8], route: &DemuxRoute) -> bool {
    match pkt.first().map(|b| b >> 4) {
        Some(4) => match route.virtual_ipv4 {
            Some(vip) => rewrite_ipv4_addr(pkt, vip, true),
            None => false,
        },
        Some(6) => match route.virtual_ipv6 {
            Some(vip) => rewrite_ipv6_addr(pkt, vip, true),
            None => false,
        },
        _ => false,
    }
}

fn parse_ip_addrs(pkt: &[u8]) -> Option<(IpAddr, IpAddr)> {
    match pkt.first().map(|b| b >> 4) {
        Some(4) if pkt.len() >= 20 => {
            let src = Ipv4Addr::new(pkt[12], pkt[13], pkt[14], pkt[15]);
            let dst = Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
            Some((IpAddr::V4(src), IpAddr::V4(dst)))
        }
        Some(6) if pkt.len() >= 40 => {
            let src: [u8; 16] = pkt[8..24].try_into().ok()?;
            let dst: [u8; 16] = pkt[24..40].try_into().ok()?;
            Some((IpAddr::V6(src.into()), IpAddr::V6(dst.into())))
        }
        _ => None,
    }
}

fn ipv6_l4_offset(pkt: &[u8]) -> Option<(u8, usize)> {
    if pkt.len() < 40 || (pkt[0] >> 4) != 6 {
        return None;
    }
    let mut next = pkt[6];
    let mut off = 40usize;
    loop {
        match next {
            0 | 43 | 60 => {
                if off + 2 > pkt.len() {
                    return None;
                }
                next = pkt[off];
                let hdr_len = (usize::from(pkt[off + 1]) + 1) * 8;
                off = off.checked_add(hdr_len)?;
                if off > pkt.len() {
                    return None;
                }
            }
            44 => {
                if off + 8 > pkt.len() {
                    return None;
                }
                let frag = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) >> 3;
                if frag != 0 {
                    return None;
                }
                next = pkt[off];
                off += 8;
            }
            _ => return Some((next, off)),
        }
    }
}

fn tcp_ports(pkt: &[u8]) -> Option<(u16, u16)> {
    let (proto, l4) = match pkt.first().map(|b| b >> 4) {
        Some(4) if pkt.len() >= 20 => {
            let ihl = usize::from(pkt[0] & 0x0f) * 4;
            let frag = u16::from_be_bytes([pkt[6], pkt[7]]) & 0x1fff;
            if ihl < 20 || ihl > pkt.len() || frag != 0 {
                return None;
            }
            (pkt[9], ihl)
        }
        Some(6) => ipv6_l4_offset(pkt)?,
        _ => return None,
    };
    if proto != PROTO_TCP || l4 + 4 > pkt.len() {
        return None;
    }
    Some((
        u16::from_be_bytes([pkt[l4], pkt[l4 + 1]]),
        u16::from_be_bytes([pkt[l4 + 2], pkt[l4 + 3]]),
    ))
}

fn rfc1624_update_u16(hc: u16, old: u16, new: u16) -> u16 {
    let mut sum = u32::from(!hc) + u32::from(!old) + u32::from(new);
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn update_cksum_bytes(slot: &mut [u8], old: &[u8], new: &[u8], is_udp: bool) {
    let mut hc = u16::from_be_bytes([slot[0], slot[1]]);
    if is_udp && hc == 0 {
        return;
    }
    for (o, n) in old.chunks_exact(2).zip(new.chunks_exact(2)) {
        hc = rfc1624_update_u16(
            hc,
            u16::from_be_bytes([o[0], o[1]]),
            u16::from_be_bytes([n[0], n[1]]),
        );
    }
    if is_udp && hc == 0 {
        hc = 0xffff;
    }
    slot.copy_from_slice(&hc.to_be_bytes());
}

/// Rewrites an IPv4 source or destination address and updates IPv4/TCP/UDP/ICMPv4 checksums.
pub fn rewrite_ipv4_addr(packet: &mut [u8], new_ip: Ipv4Addr, is_src: bool) -> bool {
    if packet.len() < 20 || (packet[0] >> 4) != 4 {
        return false;
    }
    let ihl = usize::from(packet[0] & 0x0f) * 4;
    if ihl < 20 || ihl > packet.len() {
        return false;
    }
    let range = if is_src { 12..16 } else { 16..20 };
    let old_bytes: [u8; 4] = packet[range.clone()].try_into().expect("4 ipv4 bytes");
    let new_bytes = new_ip.octets();
    if old_bytes == new_bytes {
        return true;
    }
    packet[range].copy_from_slice(&new_bytes);
    packet[10..12].copy_from_slice(&[0, 0]);
    let ip_cksum = internet_checksum(&packet[..ihl]);
    packet[10..12].copy_from_slice(&ip_cksum.to_be_bytes());

    let frag_offset = u16::from_be_bytes([packet[6], packet[7]]) & 0x1fff;
    if frag_offset != 0 {
        return true;
    }
    match packet[9] {
        PROTO_TCP if ihl + 18 <= packet.len() => {
            update_cksum_bytes(
                &mut packet[ihl + 16..ihl + 18],
                &old_bytes,
                &new_bytes,
                false,
            );
        }
        PROTO_UDP if ihl + 8 <= packet.len() => {
            update_cksum_bytes(&mut packet[ihl + 6..ihl + 8], &old_bytes, &new_bytes, true);
        }
        PROTO_ICMPV4 if !is_src && ihl + 28 <= packet.len() => {
            let icmp_type = packet[ihl];
            if matches!(icmp_type, 3 | 4 | 5 | 11 | 12) {
                let inner_off = ihl + 8;
                if rewrite_embedded_ipv4_src(&mut packet[inner_off..], old_bytes, new_bytes) {
                    packet[ihl + 2..ihl + 4].copy_from_slice(&[0, 0]);
                    let icmp_cksum = internet_checksum(&packet[ihl..]);
                    packet[ihl + 2..ihl + 4].copy_from_slice(&icmp_cksum.to_be_bytes());
                }
            }
        }
        _ => {}
    }
    true
}

fn rewrite_embedded_ipv4_src(inner: &mut [u8], old_bytes: [u8; 4], new_bytes: [u8; 4]) -> bool {
    if inner.len() < 20 || (inner[0] >> 4) != 4 {
        return false;
    }
    let ihl = usize::from(inner[0] & 0x0f) * 4;
    if ihl < 20 || ihl > inner.len() || inner[12..16] != old_bytes {
        return false;
    }
    inner[12..16].copy_from_slice(&new_bytes);
    inner[10..12].copy_from_slice(&[0, 0]);
    let cksum = internet_checksum(&inner[..ihl]);
    inner[10..12].copy_from_slice(&cksum.to_be_bytes());
    let frag_offset = u16::from_be_bytes([inner[6], inner[7]]) & 0x1fff;
    if frag_offset == 0 {
        match inner[9] {
            PROTO_TCP if ihl + 18 <= inner.len() => {
                update_cksum_bytes(
                    &mut inner[ihl + 16..ihl + 18],
                    &old_bytes,
                    &new_bytes,
                    false,
                );
            }
            PROTO_UDP if ihl + 8 <= inner.len() => {
                update_cksum_bytes(&mut inner[ihl + 6..ihl + 8], &old_bytes, &new_bytes, true);
            }
            _ => {}
        }
    }
    true
}

/// Rewrites an IPv6 source or destination address and updates TCP/UDP/ICMPv6 checksums.
pub fn rewrite_ipv6_addr(packet: &mut [u8], new_ip: Ipv6Addr, is_src: bool) -> bool {
    if packet.len() < 40 || (packet[0] >> 4) != 6 {
        return false;
    }
    let range = if is_src { 8..24 } else { 24..40 };
    let old_bytes: [u8; 16] = packet[range.clone()].try_into().expect("16 ipv6 bytes");
    let new_bytes = new_ip.octets();
    if old_bytes == new_bytes {
        return true;
    }
    let l4_info = ipv6_l4_offset(packet);
    packet[range].copy_from_slice(&new_bytes);
    let Some((next, l4)) = l4_info else {
        return true;
    };
    match next {
        PROTO_TCP if l4 + 18 <= packet.len() => {
            update_cksum_bytes(&mut packet[l4 + 16..l4 + 18], &old_bytes, &new_bytes, false);
        }
        PROTO_UDP if l4 + 8 <= packet.len() => {
            update_cksum_bytes(&mut packet[l4 + 6..l4 + 8], &old_bytes, &new_bytes, true);
        }
        PROTO_ICMPV6 if l4 + 4 <= packet.len() => {
            if !is_src && packet[l4] < 128 && l4 + 8 + 40 <= packet.len() {
                let inner_src = l4 + 8 + 8;
                if packet[inner_src..inner_src + 16] == old_bytes {
                    packet[inner_src..inner_src + 16].copy_from_slice(&new_bytes);
                }
                let src = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[8..24]).expect("v6 src"));
                let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).expect("v6 dst"));
                packet[l4 + 2..l4 + 4].copy_from_slice(&[0, 0]);
                let cksum = icmpv6_checksum(src, dst, &packet[l4..]);
                packet[l4 + 2..l4 + 4].copy_from_slice(&cksum.to_be_bytes());
            } else {
                update_cksum_bytes(&mut packet[l4 + 2..l4 + 4], &old_bytes, &new_bytes, false);
            }
        }
        _ => {}
    }
    true
}

fn icmpv6_checksum(src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> u16 {
    pseudo_l4_checksum_v6(src, dst, PROTO_ICMPV6, payload)
}

fn pseudo_l4_checksum_v6(src: Ipv6Addr, dst: Ipv6Addr, proto: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in src.octets().chunks_exact(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    for pair in dst.octets().chunks_exact(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    let len_bytes = (payload.len() as u32).to_be_bytes();
    sum += u32::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
    sum += u32::from(u16::from_be_bytes([len_bytes[2], len_bytes[3]]));
    sum += u32::from(proto);
    let mut chunks = payload.chunks_exact(2);
    for pair in &mut chunks {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += u32::from(u16::from_be_bytes([rem, 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet_io::memory;
    use crate::vlan::icmp::{build_icmpv4_frag_needed, build_icmpv6_packet_too_big};
    use std::time::Duration;

    fn pseudo_v4_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, l4: &[u8]) -> u16 {
        let mut buf = Vec::with_capacity(12 + l4.len());
        buf.extend_from_slice(&src.octets());
        buf.extend_from_slice(&dst.octets());
        buf.push(0);
        buf.push(proto);
        buf.extend_from_slice(&(l4.len() as u16).to_be_bytes());
        buf.extend_from_slice(l4);
        internet_checksum(&buf)
    }

    fn build_ipv4(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, l4: &[u8]) -> Vec<u8> {
        let total = 20 + l4.len();
        let mut pkt = vec![0u8; total];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        pkt[6] = 0x40;
        pkt[8] = 64;
        pkt[9] = proto;
        pkt[12..16].copy_from_slice(&src.octets());
        pkt[16..20].copy_from_slice(&dst.octets());
        let c = internet_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&c.to_be_bytes());
        pkt[20..].copy_from_slice(l4);
        pkt
    }

    fn build_ipv6(src: Ipv6Addr, dst: Ipv6Addr, proto: u8, l4: &[u8]) -> Vec<u8> {
        let mut pkt = vec![0u8; 40 + l4.len()];
        pkt[0] = 0x60;
        pkt[4..6].copy_from_slice(&(l4.len() as u16).to_be_bytes());
        pkt[6] = proto;
        pkt[7] = 64;
        pkt[8..24].copy_from_slice(&src.octets());
        pkt[24..40].copy_from_slice(&dst.octets());
        pkt[40..].copy_from_slice(l4);
        pkt
    }

    #[test]
    fn ipv4_tcp_udp_and_icmp_rewrites_match_full_recomputation() {
        let old_src = Ipv4Addr::new(10, 0, 0, 2);
        let new_src = Ipv4Addr::new(100, 64, 99, 3);
        let dst = Ipv4Addr::new(172, 28, 50, 1);

        let mut tcp = vec![0u8; 24];
        tcp[0..2].copy_from_slice(&50000u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&8080u16.to_be_bytes());
        tcp[12] = 0x50;
        tcp[20..24].copy_from_slice(b"ping");
        let c = pseudo_v4_checksum(old_src, dst, PROTO_TCP, &tcp);
        tcp[16..18].copy_from_slice(&c.to_be_bytes());
        let mut pkt = build_ipv4(old_src, dst, PROTO_TCP, &tcp);
        assert!(rewrite_ipv4_addr(&mut pkt, new_src, true));
        assert_eq!(internet_checksum(&pkt[..20]), 0);
        let mut expected_l4 = pkt[20..].to_vec();
        expected_l4[16..18].copy_from_slice(&[0, 0]);
        assert_eq!(
            &pkt[36..38],
            &pseudo_v4_checksum(new_src, dst, PROTO_TCP, &expected_l4).to_be_bytes()
        );

        let mut udp = vec![0u8; 12];
        udp[0..2].copy_from_slice(&40000u16.to_be_bytes());
        udp[2..4].copy_from_slice(&53u16.to_be_bytes());
        udp[4..6].copy_from_slice(&(12u16).to_be_bytes());
        udp[8..12].copy_from_slice(b"test");
        let uc = pseudo_v4_checksum(old_src, dst, PROTO_UDP, &udp);
        udp[6..8].copy_from_slice(&uc.to_be_bytes());
        let mut upkt = build_ipv4(old_src, dst, PROTO_UDP, &udp);
        assert!(rewrite_ipv4_addr(&mut upkt, new_src, true));
        let mut expected_udp = upkt[20..].to_vec();
        expected_udp[6..8].copy_from_slice(&[0, 0]);
        let want_uc = pseudo_v4_checksum(new_src, dst, PROTO_UDP, &expected_udp);
        assert_eq!(
            &upkt[26..28],
            &(if want_uc == 0 { 0xffff } else { want_uc }).to_be_bytes()
        );

        // ICMPv4 Fragmentation Needed error rewrites outer dst and embedded src.
        let mut icmp_err = build_icmpv4_frag_needed(dst, &pkt, 1280).unwrap();
        assert!(rewrite_ipv4_addr(&mut icmp_err, old_src, false));
        assert_eq!(internet_checksum(&icmp_err[..20]), 0);
        assert_eq!(internet_checksum(&icmp_err[20..]), 0);
        assert_eq!(&icmp_err[16..20], &old_src.octets());
        assert_eq!(&icmp_err[40..44], &old_src.octets());
        assert_eq!(internet_checksum(&icmp_err[28..48]), 0);
    }

    #[test]
    fn ipv6_tcp_udp_and_icmpv6_rewrites_match_full_recomputation() {
        let old_src = DEFAULT_TUN_IPV6;
        let new_src: Ipv6Addr = "fd7a:115c:a1e0:10::3".parse().unwrap();
        let dst: Ipv6Addr = "fd7a:115c:a1e0:10::2".parse().unwrap();

        let mut tcp = vec![0u8; 24];
        tcp[0..2].copy_from_slice(&51000u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&443u16.to_be_bytes());
        tcp[12] = 0x50;
        tcp[20..24].copy_from_slice(b"data");
        let tc = pseudo_l4_checksum_v6(old_src, dst, PROTO_TCP, &tcp);
        tcp[16..18].copy_from_slice(&tc.to_be_bytes());
        let mut pkt = build_ipv6(old_src, dst, PROTO_TCP, &tcp);
        assert!(rewrite_ipv6_addr(&mut pkt, new_src, true));
        let mut check_tcp = pkt[40..].to_vec();
        check_tcp[16..18].copy_from_slice(&[0, 0]);
        assert_eq!(
            &pkt[56..58],
            &pseudo_l4_checksum_v6(new_src, dst, PROTO_TCP, &check_tcp).to_be_bytes()
        );

        let mut ptb = build_icmpv6_packet_too_big(dst, &pkt, 1280).unwrap();
        assert!(rewrite_ipv6_addr(&mut ptb, old_src, false));
        assert_eq!(&ptb[24..40], &old_src.octets());
        assert_eq!(&ptb[56..72], &old_src.octets());
        let mut check_icmp = ptb[40..].to_vec();
        check_icmp[2..4].copy_from_slice(&[0, 0]);
        assert_eq!(
            &ptb[42..44],
            &icmpv6_checksum(dst, old_src, &check_icmp).to_be_bytes()
        );
    }

    #[tokio::test]
    async fn longest_prefix_demux_isolates_vlans_and_proxy() {
        let (host_tun, stack_tun) = memory::pair();
        let (demux, mut proxy_io) = SingleTunDemux::spawn(stack_tun, DEFAULT_TUN_IPV4, None);
        let (mut vlan_a_io, vlan_a_tx) = demux.create_vlan_io("a");
        let (mut vlan_b_io, vlan_b_tx) = demux.create_vlan_io("b");
        demux.update_routes(vec![
            DemuxRoute {
                cidr: "10.20.0.0/16".parse().unwrap(),
                vlan_id: "a".into(),
                virtual_ipv4: Some(Ipv4Addr::new(100, 64, 1, 2)),
                virtual_ipv6: None,
                tx: vlan_a_tx,
            },
            DemuxRoute {
                cidr: "10.20.1.0/24".parse().unwrap(),
                vlan_id: "b".into(),
                virtual_ipv4: Some(Ipv4Addr::new(100, 64, 2, 2)),
                virtual_ipv6: None,
                tx: vlan_b_tx,
            },
        ]);

        let echo = [8u8, 0, 0xf7, 0xff, 0, 0, 0, 0];
        host_tun.inject(&build_ipv4(
            DEFAULT_TUN_IPV4,
            Ipv4Addr::new(10, 20, 1, 5),
            PROTO_ICMPV4,
            &echo,
        ));
        host_tun.inject(&build_ipv4(
            DEFAULT_TUN_IPV4,
            Ipv4Addr::new(10, 20, 2, 5),
            PROTO_ICMPV4,
            &echo,
        ));
        host_tun.inject(&build_ipv4(
            DEFAULT_TUN_IPV4,
            Ipv4Addr::new(8, 8, 8, 8),
            PROTO_ICMPV4,
            &echo,
        ));

        let mut buf = [0u8; 2048];
        let n_b = tokio::time::timeout(Duration::from_secs(2), vlan_b_io.read_packet(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[12..16], &[100, 64, 2, 2]);
        assert_eq!(&buf[16..20], &[10, 20, 1, 5]);
        assert!(n_b > 20);

        let _ = tokio::time::timeout(Duration::from_secs(2), vlan_a_io.read_packet(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[12..16], &[100, 64, 1, 2]);
        assert_eq!(&buf[16..20], &[10, 20, 2, 5]);

        let _ = tokio::time::timeout(Duration::from_secs(2), proxy_io.read_packet(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[12..16], &[10, 0, 0, 2]);
        assert_eq!(&buf[16..20], &[8, 8, 8, 8]);

        demux.shutdown();
    }
}
