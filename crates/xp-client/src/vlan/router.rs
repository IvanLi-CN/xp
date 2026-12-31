//! Per-Virtual-LAN L3 packet forwarding pump bypassing `smoltcp`.

use crate::packet_io::PacketIo;
use crate::vlan::VlanCounters;
use crate::vlan::icmp::{build_icmpv4_frag_needed, build_icmpv6_packet_too_big, is_ipv4_df_set};
use crate::vlan_config::ProjectedVirtualLan;
use anyhow::{Result, bail};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};
use xp_proxy_core::vlan_wire::{
    FRAME_ERROR_CLOSE, FRAME_L3_PACKET, FRAME_PING, FRAME_PONG, ServerReady,
    VLAN_IDLE_TIMEOUT_SECS, decode_error_close, decode_ping_pong, encode_ping_pong,
    inspect_ip_packet, read_vlan_frame, write_vlan_frame,
};

/// Buffer sized larger than `VLAN_MAX_PAYLOAD_MTU` so oversized packets are detected cleanly.
const TUN_READ_BUF_LEN: usize = 4096;

/// Validated prefix sets used for bidirectional L3 packet filtering on one Virtual LAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVlanPolicy {
    pub virtual_ipv4: Option<Ipv4Addr>,
    pub virtual_ipv6: Option<Ipv6Addr>,
    pub virtual_ipv4_cidr: Option<Ipv4Net>,
    pub virtual_ipv6_cidr: Option<Ipv6Net>,
    pub exported_subnets: Vec<IpNet>,
    pub remote_subnets: Vec<IpNet>,
    pub payload_mtu: u16,
    pub allow_subnet_export: bool,
}

impl ParsedVlanPolicy {
    pub fn from_projected(vlan: &ProjectedVirtualLan, allow_subnet_export: bool) -> Result<Self> {
        let v4 = vlan.virtual_ipv4_with_prefix()?;
        let v6 = vlan.virtual_ipv6_with_prefix()?;
        let v4_net = vlan
            .virtual_ipv4_cidr
            .as_deref()
            .map(str::parse::<Ipv4Net>)
            .transpose()?;
        let v6_net = vlan
            .virtual_ipv6_cidr
            .as_deref()
            .map(str::parse::<Ipv6Net>)
            .transpose()?;
        let mut exported_subnets = Vec::new();
        if allow_subnet_export {
            for entry in &vlan.exported_subnets {
                let net: IpNet = entry.cidr.parse()?;
                exported_subnets.push(net);
            }
        }
        let mut remote_subnets = Vec::new();
        for entry in &vlan.remote_subnets {
            let net: IpNet = entry.cidr.parse()?;
            remote_subnets.push(net);
        }
        if v4.is_none() && v6.is_none() {
            bail!("virtual_lan {} has no virtual address", vlan.vlan_id);
        }
        Ok(Self {
            virtual_ipv4: v4.map(|(ip, _)| ip),
            virtual_ipv6: v6.map(|(ip, _)| ip),
            virtual_ipv4_cidr: v4_net,
            virtual_ipv6_cidr: v6_net,
            exported_subnets,
            remote_subnets,
            payload_mtu: vlan.payload_mtu,
            allow_subnet_export,
        })
    }

    fn matches_local_ip(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.virtual_ipv4 == Some(v4),
            IpAddr::V6(v6) => self.virtual_ipv6 == Some(v6),
        }
    }

    fn matches_exported(&self, ip: IpAddr) -> bool {
        self.allow_subnet_export && self.exported_subnets.iter().any(|net| net.contains(&ip))
    }

    fn matches_local_or_exported(&self, ip: IpAddr) -> bool {
        self.matches_local_ip(ip) || self.matches_exported(ip)
    }

    fn matches_vlan_range(&self, ip: IpAddr) -> bool {
        let in_virtual = match ip {
            IpAddr::V4(v4) => self.virtual_ipv4_cidr.is_some_and(|net| net.contains(&v4)),
            IpAddr::V6(v6) => self.virtual_ipv6_cidr.is_some_and(|net| net.contains(&v6)),
        };
        in_virtual || self.remote_subnets.iter().any(|net| net.contains(&ip))
    }

    pub fn allows_outbound(&self, src: IpAddr, dst: IpAddr) -> bool {
        self.matches_local_or_exported(src)
            && !self.matches_local_ip(dst)
            && self.matches_vlan_range(dst)
    }

    pub fn allows_inbound(&self, src: IpAddr, dst: IpAddr) -> bool {
        self.matches_local_or_exported(dst)
            && !self.matches_local_or_exported(src)
            && self.matches_vlan_range(src)
    }
}

/// Terminal outcome of one authenticated Hub stream session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    Shutdown,
    Reconfigure,
    HubClosed(String),
    IdleTimeout,
    StreamEnded(String),
}

/// Live policy and reconnect generation pushed from [`super::manager::VlanManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterConfig {
    pub policy: ParsedVlanPolicy,
    pub reconnect_gen: u64,
}

/// Keepalive and idle deadlines applied to one authenticated Virtual LAN session.
#[derive(Debug, Clone, Copy)]
pub struct SessionTiming {
    pub keepalive_override: Option<Duration>,
    pub idle_timeout: Duration,
}

/// Runs the bidirectional L3 packet relay for one authenticated Virtual LAN stream.
pub async fn run_authenticated_session<P, S>(
    io: &mut P,
    stream: S,
    ready: ServerReady,
    config_rx: &mut watch::Receiver<RouterConfig>,
    counters: &VlanCounters,
    shutdown: &mut watch::Receiver<bool>,
    timing: SessionTiming,
) -> SessionOutcome
where
    P: PacketIo + Send,
    S: AsyncRead + AsyncWrite + Send + Unpin,
{
    let initial = config_rx.borrow_and_update().clone();
    let active_reconnect_gen = initial.reconnect_gen;
    let mut policy = initial.policy;
    let effective_mtu = policy.payload_mtu.min(ready.payload_mtu);
    let keepalive = timing
        .keepalive_override
        .unwrap_or_else(|| Duration::from_secs(u64::from(ready.keepalive_secs.max(1))));
    let effective_idle = if timing.idle_timeout.is_zero() {
        Duration::from_secs(VLAN_IDLE_TIMEOUT_SECS)
    } else {
        timing.idle_timeout
    };
    let (mut stream_rx, mut stream_tx) = tokio::io::split(stream);
    let mut ping_interval = tokio::time::interval(keepalive);
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Consume the immediate first tick so keepalive waits one full period after handshake.
    ping_interval.tick().await;
    let mut ping_token = 1u64;
    let mut idle_deadline = Instant::now() + effective_idle;
    let mut tun_buf = vec![0u8; TUN_READ_BUF_LEN];

    loop {
        if *shutdown.borrow() {
            return SessionOutcome::Shutdown;
        }
        if config_rx.borrow().reconnect_gen != active_reconnect_gen {
            return SessionOutcome::Reconfigure;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return SessionOutcome::Shutdown;
                }
            }
            updated = config_rx.changed() => {
                if updated.is_ok() {
                    let next = config_rx.borrow_and_update().clone();
                    if next.reconnect_gen != active_reconnect_gen {
                        return SessionOutcome::Reconfigure;
                    }
                    policy = next.policy;
                }
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                return SessionOutcome::IdleTimeout;
            }
            _ = ping_interval.tick() => {
                let token = ping_token;
                ping_token = ping_token.wrapping_add(1);
                if let Err(err) = write_vlan_frame(
                    &mut stream_tx,
                    FRAME_PING,
                    ready.assigned_peer_slot_id,
                    0,
                    &encode_ping_pong(token),
                ).await {
                    return SessionOutcome::StreamEnded(err.to_string());
                }
            }
            read_tun = io.read_packet(&mut tun_buf) => {
                let n = match read_tun {
                    Ok(n) => n,
                    Err(err) => return SessionOutcome::StreamEnded(format!("tun read: {err}")),
                };
                let packet = &tun_buf[..n];
                let summary = match inspect_ip_packet(packet) {
                    Ok(summary) => summary,
                    Err(_) => {
                        counters.invalid_dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                };
                if n > usize::from(effective_mtu) {
                    if let Some(reply) = synthesize_mtu_icmp(packet, &policy, effective_mtu) {
                        if io.write_packet(&reply).await.is_ok() {
                            counters.mtu_icmp_sent.fetch_add(1, Ordering::Relaxed);
                        }
                    } else {
                        counters.invalid_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
                if !policy.allows_outbound(summary.src, summary.dst) {
                    counters.rpf_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                if let Err(err) = write_vlan_frame(
                    &mut stream_tx,
                    FRAME_L3_PACKET,
                    ready.assigned_peer_slot_id,
                    0,
                    packet,
                ).await {
                    return SessionOutcome::StreamEnded(err.to_string());
                }
                counters.tx_packets.fetch_add(1, Ordering::Relaxed);
                counters.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            read_hub = read_vlan_frame(&mut stream_rx, usize::from(effective_mtu)) => {
                let frame = match read_hub {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return SessionOutcome::StreamEnded("hub EOF".into()),
                    Err(err) => return SessionOutcome::StreamEnded(err.to_string()),
                };
                idle_deadline = Instant::now() + effective_idle;
                match frame.frame_type {
                    FRAME_L3_PACKET => {
                        let summary = match inspect_ip_packet(&frame.payload) {
                            Ok(summary) => summary,
                            Err(_) => {
                                counters.invalid_dropped.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        };
                        if !policy.allows_inbound(summary.src, summary.dst) {
                            counters.rpf_dropped.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        if let Err(err) = io.write_packet(&frame.payload).await {
                            return SessionOutcome::StreamEnded(format!("tun write: {err}"));
                        }
                        counters.rx_packets.fetch_add(1, Ordering::Relaxed);
                        counters
                            .rx_bytes
                            .fetch_add(frame.payload.len() as u64, Ordering::Relaxed);
                    }
                    FRAME_PING => {
                        let Ok(token) = decode_ping_pong(&frame.payload) else {
                            counters.invalid_dropped.fetch_add(1, Ordering::Relaxed);
                            continue;
                        };
                        if let Err(err) = write_vlan_frame(
                            &mut stream_tx,
                            FRAME_PONG,
                            ready.assigned_peer_slot_id,
                            0,
                            &encode_ping_pong(token),
                        ).await {
                            return SessionOutcome::StreamEnded(err.to_string());
                        }
                    }
                    FRAME_PONG => {
                        if decode_ping_pong(&frame.payload).is_err() {
                            counters.invalid_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    FRAME_ERROR_CLOSE => {
                        let reason = decode_error_close(&frame.payload)
                            .unwrap_or_else(|_| "protocol_error".into());
                        return SessionOutcome::HubClosed(reason);
                    }
                    _ => {
                        counters.invalid_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

fn synthesize_mtu_icmp(packet: &[u8], policy: &ParsedVlanPolicy, mtu: u16) -> Option<Vec<u8>> {
    match packet.first().map(|b| b >> 4) {
        Some(6) => {
            let src = policy.virtual_ipv6?;
            build_icmpv6_packet_too_big(src, packet, u32::from(mtu))
        }
        Some(4) if is_ipv4_df_set(packet) => {
            let src = policy.virtual_ipv4?;
            build_icmpv4_frag_needed(src, packet, mtu)
        }
        _ => None,
    }
}
