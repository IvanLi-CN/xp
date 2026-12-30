//! Synthesizes RFC-compliant ICMPv4 Fragmentation Needed and ICMPv6 Packet Too Big replies.

use std::net::{Ipv4Addr, Ipv6Addr};

const ICMPV4_PROTO: u8 = 1;
const ICMPV6_PROTO: u8 = 58;
const IPV4_MIN_TOTAL_MTU: usize = 576;
const IPV6_MIN_LINK_MTU: usize = 1280;

/// True when `packet` is an IPv4 header with the Don't Fragment bit (`0x4000`) set.
pub fn is_ipv4_df_set(packet: &[u8]) -> bool {
    packet.len() >= 20 && (packet[0] >> 4) == 4 && (packet[6] & 0x40) != 0
}

/// Computes the standard RFC 1071 ones-complement Internet checksum.
pub fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for pair in &mut chunks {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += u32::from(u16::from_be_bytes([rem, 0]));
    }
    fold_checksum(sum)
}

fn fold_checksum(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn icmpv6_checksum(src: Ipv6Addr, dst: Ipv6Addr, icmp: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in src.octets().chunks_exact(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    for pair in dst.octets().chunks_exact(2) {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    let len_bytes = (icmp.len() as u32).to_be_bytes();
    sum += u32::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
    sum += u32::from(u16::from_be_bytes([len_bytes[2], len_bytes[3]]));
    sum += u32::from(ICMPV6_PROTO);
    let mut chunks = icmp.chunks_exact(2);
    for pair in &mut chunks {
        sum += u32::from(u16::from_be_bytes([pair[0], pair[1]]));
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += u32::from(u16::from_be_bytes([rem, 0]));
    }
    fold_checksum(sum)
}

/// Builds an ICMPv4 Destination Unreachable / Fragmentation Needed (Type 3, Code 4) datagram.
///
/// Returns `None` when the input is not IPv4, lacks DF=1, or is itself an ICMPv4 error.
pub fn build_icmpv4_frag_needed(
    src_ip: Ipv4Addr,
    original: &[u8],
    next_hop_mtu: u16,
) -> Option<Vec<u8>> {
    if original.len() < 20 || (original[0] >> 4) != 4 || (original[6] & 0x40) == 0 {
        return None;
    }
    let ihl = usize::from(original[0] & 0x0f) * 4;
    if ihl < 20 || ihl > original.len() {
        return None;
    }
    if original[9] == ICMPV4_PROTO
        && original
            .get(ihl)
            .is_some_and(|&icmp_type| matches!(icmp_type, 3 | 4 | 5 | 11 | 12))
    {
        return None;
    }
    let dst_ip = Ipv4Addr::new(original[12], original[13], original[14], original[15]);
    let quote_limit = IPV4_MIN_TOTAL_MTU - 28;
    let quote_len = original.len().min(quote_limit);
    let total_len = 20 + 8 + quote_len;
    let mut out = vec![0u8; total_len];

    out[0] = 0x45;
    out[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    out[8] = 64;
    out[9] = ICMPV4_PROTO;
    out[12..16].copy_from_slice(&src_ip.octets());
    out[16..20].copy_from_slice(&dst_ip.octets());
    let ip_cksum = internet_checksum(&out[..20]);
    out[10..12].copy_from_slice(&ip_cksum.to_be_bytes());

    out[20] = 3;
    out[21] = 4;
    out[26..28].copy_from_slice(&next_hop_mtu.to_be_bytes());
    out[28..28 + quote_len].copy_from_slice(&original[..quote_len]);
    let icmp_cksum = internet_checksum(&out[20..]);
    out[22..24].copy_from_slice(&icmp_cksum.to_be_bytes());
    Some(out)
}

/// Builds an ICMPv6 Packet Too Big (Type 2, Code 0) datagram per RFC 4443 section 3.2.
///
/// Returns `None` when the input is not IPv6 or is itself an ICMPv6 error message.
pub fn build_icmpv6_packet_too_big(src_ip: Ipv6Addr, original: &[u8], mtu: u32) -> Option<Vec<u8>> {
    if original.len() < 40 || (original[0] >> 4) != 6 {
        return None;
    }
    if original[6] == ICMPV6_PROTO && original.get(40).is_some_and(|&icmp_type| icmp_type < 128) {
        return None;
    }
    let mut dst_bytes = [0u8; 16];
    dst_bytes.copy_from_slice(&original[8..24]);
    let dst_ip = Ipv6Addr::from(dst_bytes);
    let quote_limit = IPV6_MIN_LINK_MTU - 48;
    let quote_len = original.len().min(quote_limit);
    let icmp_len = 8 + quote_len;
    let mut out = vec![0u8; 40 + icmp_len];

    out[0] = 0x60;
    out[4..6].copy_from_slice(&(icmp_len as u16).to_be_bytes());
    out[6] = ICMPV6_PROTO;
    out[7] = 64;
    out[8..24].copy_from_slice(&src_ip.octets());
    out[24..40].copy_from_slice(&dst_ip.octets());

    out[40] = 2;
    out[41] = 0;
    out[44..48].copy_from_slice(&mtu.to_be_bytes());
    out[48..48 + quote_len].copy_from_slice(&original[..quote_len]);
    let cksum = icmpv6_checksum(src_ip, dst_ip, &out[40..]);
    out[42..44].copy_from_slice(&cksum.to_be_bytes());
    Some(out)
}
