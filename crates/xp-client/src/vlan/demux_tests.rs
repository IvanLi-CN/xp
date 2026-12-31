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
    let mut check_embedded_tcp = ptb[88..].to_vec();
    check_embedded_tcp[16..18].copy_from_slice(&[0, 0]);
    assert_eq!(
        &ptb[104..106],
        &pseudo_l4_checksum_v6(old_src, dst, PROTO_TCP, &check_embedded_tcp).to_be_bytes()
    );
    let mut check_icmp = ptb[40..].to_vec();
    check_icmp[2..4].copy_from_slice(&[0, 0]);
    assert_eq!(
        &ptb[42..44],
        &icmpv6_checksum(dst, old_src, &check_icmp).to_be_bytes()
    );
}

#[tokio::test]
async fn dialer_receives_icmp_mtu_errors_and_effective_mtu_clamps() {
    let (host_tun, stack_tun) = memory::pair();
    let (demux, _proxy_io) =
        SingleTunDemux::spawn(stack_tun, DEFAULT_TUN_IPV4, Some(DEFAULT_TUN_IPV6));
    let (mut vlan_io, vlan_tx) = demux.create_vlan_io("mtu");
    let vip_v4 = Ipv4Addr::new(100, 64, 99, 3);
    let dst_v4 = Ipv4Addr::new(172, 28, 50, 1);
    let vip_v6: Ipv6Addr = "fd7a:115c:a1e0:99::3".parse().unwrap();
    let dst_v6: Ipv6Addr = "fd7a:115c:a1e0:99::2".parse().unwrap();
    demux.update_routes(vec![
        DemuxRoute {
            cidr: "172.28.50.0/24".parse().unwrap(),
            vlan_id: "mtu".into(),
            virtual_ipv4: Some(vip_v4),
            virtual_ipv6: Some(vip_v6),
            payload_mtu: 1280,
            tx: vlan_tx.clone(),
        },
        DemuxRoute {
            cidr: "fd7a:115c:a1e0:99::/64".parse().unwrap(),
            vlan_id: "mtu".into(),
            virtual_ipv4: Some(vip_v4),
            virtual_ipv6: Some(vip_v6),
            payload_mtu: 1380,
            tx: vlan_tx,
        },
    ]);
    let link = demux.dialer_link();
    assert_eq!(link.effective_mtu(), 1280);
    let mut dialer_rx = demux.take_dialer_inbound_rx().unwrap();
    link.register_flow((IpAddr::V4(dst_v4), 8080, 61001));
    link.register_flow((IpAddr::V6(dst_v6), 8443, 61002));

    let mut tcp4 = vec![0u8; 24];
    tcp4[0..2].copy_from_slice(&61001u16.to_be_bytes());
    tcp4[2..4].copy_from_slice(&8080u16.to_be_bytes());
    tcp4[12] = 0x50;
    let orig4 = build_ipv4(vip_v4, dst_v4, PROTO_TCP, &tcp4);
    let frag4 = build_icmpv4_frag_needed(dst_v4, &orig4, 1280).unwrap();
    vlan_io.write_packet(&frag4).await.unwrap();
    let got4 = tokio::time::timeout(Duration::from_secs(2), dialer_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got4[16..20], &DIALER_STACK_IPV4.octets());
    assert_eq!(internet_checksum(&got4[20..]), 0);

    let mut tcp6 = vec![0u8; 24];
    tcp6[0..2].copy_from_slice(&61002u16.to_be_bytes());
    tcp6[2..4].copy_from_slice(&8443u16.to_be_bytes());
    tcp6[12] = 0x50;
    let c6 = pseudo_l4_checksum_v6(vip_v6, dst_v6, PROTO_TCP, &tcp6);
    tcp6[16..18].copy_from_slice(&c6.to_be_bytes());
    let orig6 = build_ipv6(vip_v6, dst_v6, PROTO_TCP, &tcp6);
    let ptb6 = build_icmpv6_packet_too_big(dst_v6, &orig6, 1280).unwrap();
    vlan_io.write_packet(&ptb6).await.unwrap();
    let got6 = tokio::time::timeout(Duration::from_secs(2), dialer_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got6[24..40], &DIALER_STACK_IPV6.octets());
    assert!(host_tun.drain().is_empty());

    demux.shutdown();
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
            payload_mtu: 1380,
            tx: vlan_a_tx,
        },
        DemuxRoute {
            cidr: "10.20.1.0/24".parse().unwrap(),
            vlan_id: "b".into(),
            virtual_ipv4: Some(Ipv4Addr::new(100, 64, 2, 2)),
            virtual_ipv6: None,
            payload_mtu: 1380,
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
