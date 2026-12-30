//! Cross-platform unit tests for `VlanRouter`, `VlanManager`, ICMP synthesis, and revocation.

use super::dial::{ResolvedHubEndpoint, VlanHubDialer};
use super::icmp::{build_icmpv4_frag_needed, build_icmpv6_packet_too_big, internet_checksum};
use super::manager::{VlanManager, VlanManagerTiming};
use super::router::ParsedVlanPolicy;
use super::{UnmountReason, VlanEvent, VlanStatusKind};
use crate::config::{
    Endpoint, ProjectedExportedSubnet, ProjectedRemoteSubnet, ProjectedVirtualLan,
};
use crate::config::{ServerConfig, TransportConfig};
use crate::packet_io::memory;
use crate::vlan_config::{VlanMountPrefs, VlanSnatMode, ensure_subnet_export_allowed_for};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use xp_proxy_core::vlan_auth::verify_auth_transcript;
use xp_proxy_core::vlan_auth::{
    VlanAuthContext, generate_seed, public_key_from_seed, random_nonce,
};
use xp_proxy_core::vlan_wire::{
    ClientHello, ERROR_MEMBERSHIP_BANNED, ERROR_PEER_REVOKED, FRAME_CLIENT_AUTH,
    FRAME_CLIENT_HELLO, FRAME_ERROR_CLOSE, FRAME_L3_PACKET, FRAME_SERVER_CHALLENGE,
    FRAME_SERVER_READY, ServerReady, VLAN_HANDSHAKE_MAX_FRAME_LEN, decode_client_auth,
    encode_error_close, read_vlan_frame, write_vlan_frame,
};
use xp_transport::{Flow, SocketProtector, VlanDialError, socket_protector_fn};

fn make_endpoint(id: &str) -> Endpoint {
    Endpoint {
        id: id.into(),
        name: id.into(),
        node_id: Some("node-hub".into()),
        node_name: None,
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: "198.51.100.1:443".into(),
            transport: TransportConfig::Hysteria2 {
                server_name: "edge.example.com".into(),
                auth: "u:p".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    }
}

fn make_vlan(
    vlan_id: &str,
    v4_ip: &str,
    v6_ip: &str,
    hub_ids: Vec<&str>,
    exported: Vec<&str>,
    remote: Vec<&str>,
) -> ProjectedVirtualLan {
    ProjectedVirtualLan {
        cluster_id: "cluster-1".into(),
        user_id: "user-1".into(),
        vlan_id: vlan_id.into(),
        name: vlan_id.into(),
        virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
        virtual_ipv6_cidr: Some("fd7a:115c:a1e0:10::/64".into()),
        peer_id: format!("peer-{vlan_id}"),
        virtual_ipv4: Some(v4_ip.into()),
        virtual_ipv6: Some(v6_ip.into()),
        hub_node_id: "node-hub".into(),
        hub_endpoint_ids: hub_ids.into_iter().map(str::to_owned).collect(),
        exported_subnets: exported
            .into_iter()
            .map(|c| ProjectedExportedSubnet {
                cidr: c.into(),
                snat_mode: VlanSnatMode::Masquerade,
            })
            .collect(),
        remote_subnets: remote
            .into_iter()
            .map(|c| ProjectedRemoteSubnet {
                cidr: c.into(),
                label: Some("lan".into()),
                peer_id: "peer-remote".into(),
            })
            .collect(),
        payload_mtu: 1380,
    }
}

fn make_ipv4_udp(src: Ipv4Addr, dst: Ipv4Addr, total_len: usize, df: bool) -> Vec<u8> {
    let mut pkt = vec![0u8; total_len];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    if df {
        pkt[6] = 0x40;
    }
    pkt[8] = 64;
    pkt[9] = 17;
    pkt[12..16].copy_from_slice(&src.octets());
    pkt[16..20].copy_from_slice(&dst.octets());
    let cksum = internet_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&cksum.to_be_bytes());
    pkt
}

fn make_ipv4_icmp_echo(src: Ipv4Addr, dst: Ipv4Addr, icmp_type: u8) -> Vec<u8> {
    let mut pkt = vec![0u8; 28];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
    pkt[8] = 64;
    pkt[9] = 1;
    pkt[12..16].copy_from_slice(&src.octets());
    pkt[16..20].copy_from_slice(&dst.octets());
    let ip_cksum = internet_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_cksum.to_be_bytes());
    pkt[20] = icmp_type;
    let icmp_cksum = internet_checksum(&pkt[20..]);
    pkt[22..24].copy_from_slice(&icmp_cksum.to_be_bytes());
    pkt
}

fn make_ipv6_udp(src: Ipv6Addr, dst: Ipv6Addr, total_len: usize) -> Vec<u8> {
    let mut pkt = vec![0u8; total_len];
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&((total_len - 40) as u16).to_be_bytes());
    pkt[6] = 17;
    pkt[7] = 64;
    pkt[8..24].copy_from_slice(&src.octets());
    pkt[24..40].copy_from_slice(&dst.octets());
    pkt
}

enum MockMode {
    EchoHub,
    OuterReject,
    ErrorClose(&'static str),
}

struct MockDialer {
    mode: Mutex<MockMode>,
    dials: AtomicUsize,
    expected_pubkey: [u8; 32],
    slot_seq: AtomicUsize,
    server_rx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    inject_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
}

impl VlanHubDialer for MockDialer {
    fn dial(
        &self,
        endpoint: &ResolvedHubEndpoint,
        vlan_id: &str,
        pipelined_hello: &[u8],
        protector: Option<Arc<dyn SocketProtector>>,
        _dns_upstream: SocketAddr,
        _allow_system_fallback: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Flow, VlanDialError>> + Send + '_>> {
        let ep_id = endpoint.endpoint_id.clone();
        let vlan_id = vlan_id.to_owned();
        let hello_bytes = pipelined_hello.to_vec();
        Box::pin(async move {
            if let Some(p) = protector {
                #[cfg(unix)]
                let res = p.protect_fd(-1, false);
                #[cfg(not(unix))]
                let res = p.protect_none();
                res.map_err(|err| VlanDialError::Protect(err.to_string()))?;
            }
            let _attempt = self.dials.fetch_add(1, Ordering::SeqCst);
            let action = {
                let mode = self.mode.lock().unwrap();
                match *mode {
                    MockMode::EchoHub => "echo",
                    MockMode::OuterReject => "outer_reject",
                    MockMode::ErrorClose(reason) => reason,
                }
            };
            if action == "outer_reject" {
                return Err(VlanDialError::OuterAuthRejected("HTTP 400".into()));
            }
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);
            let mut server_cursor = std::io::Cursor::new(hello_bytes);
            let hello_frame = read_vlan_frame(&mut server_cursor, VLAN_HANDSHAKE_MAX_FRAME_LEN)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(hello_frame.frame_type, FRAME_CLIENT_HELLO);
            let hello = ClientHello::decode(&hello_frame.payload).unwrap();
            assert_eq!(hello.vlan_id, vlan_id);
            let server_nonce = random_nonce().unwrap();
            let expected_pk = self.expected_pubkey;
            let slot = (self.slot_seq.fetch_add(1, Ordering::SeqCst) + 1) as u32;
            let rx_tap = self.server_rx.lock().unwrap().clone();
            let (inj_tx, mut inj_rx) = mpsc::unbounded_channel::<Vec<u8>>();
            *self.inject_tx.lock().unwrap() = Some(inj_tx);
            let close_code = (action != "echo").then(|| action.to_owned());

            tokio::spawn(async move {
                if let Some(reason) = close_code {
                    let payload = encode_error_close(&reason).unwrap();
                    let _ =
                        write_vlan_frame(&mut server_io, FRAME_ERROR_CLOSE, 0, 0, &payload).await;
                    return;
                }
                let _ =
                    write_vlan_frame(&mut server_io, FRAME_SERVER_CHALLENGE, 0, 0, &server_nonce)
                        .await;
                let auth_frame = read_vlan_frame(&mut server_io, VLAN_HANDSHAKE_MAX_FRAME_LEN)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(auth_frame.frame_type, FRAME_CLIENT_AUTH);
                let sig = decode_client_auth(&auth_frame.payload).unwrap();
                let ctx = VlanAuthContext {
                    cluster_id: "cluster-1",
                    hub_node_id: "node-hub",
                    endpoint_id: &ep_id,
                    vlan_id: &vlan_id,
                    user_id: "user-1",
                    peer_public_key: &expected_pk,
                    client_nonce: &hello.client_nonce,
                    server_nonce: &server_nonce,
                };
                verify_auth_transcript(&ctx, &sig).expect("valid signature");
                let ready = ServerReady {
                    assigned_peer_slot_id: slot,
                    payload_mtu: 1380,
                    keepalive_secs: 25,
                };
                write_vlan_frame(&mut server_io, FRAME_SERVER_READY, 0, 0, &ready.encode())
                    .await
                    .unwrap();
                loop {
                    tokio::select! {
                        Some(raw) = inj_rx.recv() => {
                            if write_vlan_frame(&mut server_io, FRAME_L3_PACKET, 99, slot, &raw)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        frame = read_vlan_frame(&mut server_io, 1400) => {
                            let Ok(Some(frame)) = frame else { break };
                            if frame.frame_type == FRAME_L3_PACKET {
                                if let Some(tap) = &rx_tap {
                                    let _ = tap.send(frame.payload.to_vec());
                                }
                                // Echo valid ICMP echo request back as real echo reply.
                                let mut reply = frame.payload.to_vec();
                                if reply.len() >= 28 && reply[0] >> 4 == 4 && reply[9] == 1 {
                                    let src = reply[12..16].to_vec();
                                    let dst = reply[16..20].to_vec();
                                    reply[12..16].copy_from_slice(&dst);
                                    reply[16..20].copy_from_slice(&src);
                                    reply[20] = 0;
                                    reply[22..24].fill(0);
                                    let icmp_ck = internet_checksum(&reply[20..]);
                                    reply[22..24].copy_from_slice(&icmp_ck.to_be_bytes());
                                    reply[10..12].fill(0);
                                    let ip_ck = internet_checksum(&reply[..20]);
                                    reply[10..12].copy_from_slice(&ip_ck.to_be_bytes());
                                    let _ = write_vlan_frame(
                                        &mut server_io,
                                        FRAME_L3_PACKET,
                                        99,
                                        slot,
                                        &reply,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
            });
            Ok(Box::new(client_io) as Flow)
        })
    }
}

fn fast_timing() -> VlanManagerTiming {
    VlanManagerTiming {
        keepalive_override: Some(Duration::from_secs(10)),
        idle_timeout: Duration::from_secs(30),
        refresh_cooldown: Duration::from_secs(30),
        ban_backoff_min: Duration::from_millis(200),
        ban_backoff_max: Duration::from_millis(400),
        transient_backoff_min: Duration::from_millis(30),
        transient_backoff_max: Duration::from_millis(60),
    }
}

#[tokio::test]
async fn passthrough_no_fake_echo_mtu_icmp_and_inbound_rpf() {
    let seed = generate_seed().unwrap();
    let pubkey = public_key_from_seed(&seed).unwrap();
    let (tap_tx, mut tap_rx) = mpsc::unbounded_channel();
    let dialer = Arc::new(MockDialer {
        mode: Mutex::new(MockMode::EchoHub),
        dials: AtomicUsize::new(0),
        expected_pubkey: pubkey,
        slot_seq: AtomicUsize::new(0),
        server_rx: Mutex::new(Some(tap_tx)),
        inject_tx: Mutex::new(None),
    });
    let mgr = VlanManager::new(dialer.clone(), true, fast_timing());
    mgr.set_peer_seed(Some(seed));
    let vlan = make_vlan(
        "home",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1"],
        vec!["192.168.31.0/24"],
        vec!["10.10.0.0/24"],
    );
    mgr.update_topology(&[vlan], &[make_endpoint("ep-1")], &BTreeMap::new(), true);
    let (host_end, router_end) = memory::pair();
    mgr.attach_packet_io("home", router_end).unwrap();

    wait_for_status(&mgr, "home", VlanStatusKind::Connected).await;

    // 1. Real ICMP Echo Request crosses Hub and returns real Echo Reply.
    let ping = make_ipv4_icmp_echo(
        "100.64.10.2".parse().unwrap(),
        "100.64.10.9".parse().unwrap(),
        8,
    );
    host_end.inject(&ping);
    let got_hub = tokio::time::timeout(Duration::from_secs(2), tap_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_hub, ping);
    let reply = wait_for_packet(&host_end).await;
    assert_eq!(reply[20], 0, "expected real ICMP echo reply");

    // 2. Offline IP receives NO fake Echo Reply (inject UDP to offline remote IP).
    let udp_offline = make_ipv4_udp(
        "100.64.10.2".parse().unwrap(),
        "100.64.10.200".parse().unwrap(),
        64,
        true,
    );
    host_end.inject(&udp_offline);
    let _ = tokio::time::timeout(Duration::from_secs(2), tap_rx.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        host_end.drain().is_empty(),
        "offline IP must not synthesize reply"
    );

    // 3. Oversized IPv4 DF=1 and IPv6 trigger ICMP Frag Needed / Packet Too Big.
    let big_v4 = make_ipv4_udp(
        "100.64.10.2".parse().unwrap(),
        "100.64.10.9".parse().unwrap(),
        1420,
        true,
    );
    host_end.inject(&big_v4);
    let icmp4 = wait_for_packet(&host_end).await;
    assert_eq!(icmp4[20], 3);
    assert_eq!(icmp4[21], 4);
    assert_eq!(u16::from_be_bytes([icmp4[26], icmp4[27]]), 1380);
    assert_eq!(internet_checksum(&icmp4[..20]), 0);
    assert_eq!(internet_checksum(&icmp4[20..]), 0);
    assert_eq!(&icmp4[12..16], &[100, 64, 10, 2]);

    let big_v6 = make_ipv6_udp(
        "fd7a:115c:a1e0:10::2".parse().unwrap(),
        "fd7a:115c:a1e0:10::9".parse().unwrap(),
        1420,
    );
    host_end.inject(&big_v6);
    let icmp6 = wait_for_packet(&host_end).await;
    assert_eq!(icmp6[40], 2);
    assert_eq!(icmp6[41], 0);
    assert_eq!(
        u32::from_be_bytes([icmp6[44], icmp6[45], icmp6[46], icmp6[47]]),
        1380
    );

    // 4. Spoofed inbound dst outside local/exported is dropped and counted.
    let inj_tx = dialer.inject_tx.lock().unwrap().clone().unwrap();
    inj_tx
        .send(make_ipv4_udp(
            "100.64.10.9".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
            48,
            false,
        ))
        .unwrap();
    // Spoofed src outside VLAN range is dropped too.
    inj_tx
        .send(make_ipv4_udp(
            "8.8.8.8".parse().unwrap(),
            "100.64.10.2".parse().unwrap(),
            48,
            false,
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(host_end.drain().is_empty());
    let st = mgr.statuses();
    assert_eq!(st[0].rpf_dropped, 2);
    assert_eq!(st[0].mtu_icmp_sent, 2);

    mgr.shutdown().await;
}

#[tokio::test]
async fn protect_fail_closed_and_missing_hub_isolation() {
    let seed = generate_seed().unwrap();
    let pubkey = public_key_from_seed(&seed).unwrap();
    let dialer = Arc::new(MockDialer {
        mode: Mutex::new(MockMode::EchoHub),
        dials: AtomicUsize::new(0),
        expected_pubkey: pubkey,
        slot_seq: AtomicUsize::new(0),
        server_rx: Mutex::new(None),
        inject_tx: Mutex::new(None),
    });
    let mgr = VlanManager::new(dialer.clone(), true, fast_timing());
    mgr.set_peer_seed(Some(seed));
    let failing =
        socket_protector_fn(|_, _| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")));
    mgr.notify_network_changed(Some(failing));

    let vlan_a = make_vlan(
        "vlan-a",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec![],
        vec![],
        vec![],
    );
    let mut vlan_b = make_vlan(
        "vlan-b",
        "100.64.11.2",
        "fd7a:115c:a1e0:11::2",
        vec!["ep-1"],
        vec![],
        vec![],
    );
    vlan_b.virtual_ipv4_cidr = Some("100.64.11.0/24".into());
    vlan_b.virtual_ipv6_cidr = Some("fd7a:115c:a1e0:11::/64".into());
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    mgr.set_event_sender(ev_tx);
    mgr.update_topology(
        &[vlan_a, vlan_b],
        &[make_endpoint("ep-1")],
        &BTreeMap::new(),
        true,
    );

    let (_host_b, router_b) = memory::pair();
    mgr.attach_packet_io("vlan-b", router_b).unwrap();
    wait_for_status(&mgr, "vlan-b", VlanStatusKind::Error).await;
    assert_eq!(dialer.dials.load(Ordering::SeqCst), 0);

    let mut saw_missing = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(
            ev,
            VlanEvent::RequestUnmount { ref vlan_id, reason: UnmountReason::MissingHubMembership }
            if vlan_id == "vlan-a"
        ) {
            saw_missing = true;
        }
    }
    assert!(
        saw_missing,
        "vlan-a must request unmount with missing_hub_membership"
    );
    mgr.shutdown().await;
}

#[tokio::test]
async fn revocation_stops_reconnect_and_two_round_outer_reject_backs_off() {
    let seed = generate_seed().unwrap();
    let pubkey = public_key_from_seed(&seed).unwrap();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let dialer = Arc::new(MockDialer {
        mode: Mutex::new(MockMode::ErrorClose(ERROR_PEER_REVOKED)),
        dials: AtomicUsize::new(0),
        expected_pubkey: pubkey,
        slot_seq: AtomicUsize::new(0),
        server_rx: Mutex::new(None),
        inject_tx: Mutex::new(None),
    });
    let mgr = VlanManager::new(dialer.clone(), false, fast_timing());
    mgr.set_peer_seed(Some(seed));
    mgr.set_event_sender(ev_tx);
    let vlan = make_vlan(
        "rev",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1"],
        vec![],
        vec![],
    );
    mgr.update_topology(
        std::slice::from_ref(&vlan),
        &[make_endpoint("ep-1")],
        &BTreeMap::new(),
        true,
    );
    let (_h, r) = memory::pair();
    mgr.attach_packet_io("rev", r).unwrap();
    wait_for_status(&mgr, "rev", VlanStatusKind::Revoked).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        dialer.dials.load(Ordering::SeqCst),
        1,
        "revoked must stop reconnecting"
    );

    let mut refresh_count = 0;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(
            ev,
            VlanEvent::RefreshRequested {
                reason: UnmountReason::PeerRevoked,
                ..
            }
        ) {
            refresh_count += 1;
        }
    }
    assert_eq!(refresh_count, 1);

    // Now test 2 consecutive rounds of OuterAuthRejected across all hub endpoints.
    *dialer.mode.lock().unwrap() = MockMode::OuterReject;
    dialer.dials.store(0, Ordering::SeqCst);
    let v2 = make_vlan(
        "rej",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1", "ep-2"],
        vec![],
        vec![],
    );
    mgr.update_topology(
        &[v2],
        &[make_endpoint("ep-1"), make_endpoint("ep-2")],
        &BTreeMap::new(),
        true,
    );
    let (_h2, r2) = memory::pair();
    mgr.attach_packet_io("rej", r2).unwrap();
    wait_for_status(&mgr, "rej", VlanStatusKind::BannedBackoff).await;
    assert!(
        dialer.dials.load(Ordering::SeqCst) >= 4,
        "must reject 2 full rounds"
    );

    // Verify membership_banned also unmounts immediately.
    *dialer.mode.lock().unwrap() = MockMode::ErrorClose(ERROR_MEMBERSHIP_BANNED);
    let v3 = make_vlan(
        "ban",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1"],
        vec![],
        vec![],
    );
    mgr.update_topology(&[v3], &[make_endpoint("ep-1")], &BTreeMap::new(), true);
    let (_h3, r3) = memory::pair();
    mgr.attach_packet_io("ban", r3).unwrap();
    wait_for_status(&mgr, "ban", VlanStatusKind::BannedBackoff).await;
    mgr.shutdown().await;
}

#[test]
fn subnet_export_is_blocked_when_disallowed() {
    let vlan = make_vlan(
        "mac",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1"],
        vec!["192.168.31.0/24"],
        vec!["10.10.0.0/24"],
    );
    assert!(ensure_subnet_export_allowed_for(false, &vlan.exported_subnets).is_err());
    let policy = ParsedVlanPolicy::from_projected(&vlan, false).unwrap();
    assert!(policy.exported_subnets.is_empty());
    let src: IpAddr = "10.10.0.5".parse().unwrap();
    let dst: IpAddr = "192.168.31.9".parse().unwrap();
    assert!(!policy.allows_inbound(src, dst));

    // Confirm ICMP helper functions return valid non-looping packets.
    let v4 = make_ipv4_udp(
        "100.64.10.2".parse().unwrap(),
        "100.64.10.9".parse().unwrap(),
        1420,
        true,
    );
    assert!(build_icmpv4_frag_needed("100.64.10.2".parse().unwrap(), &v4, 1380).is_some());
    let v6 = make_ipv6_udp(
        "fd7a:115c:a1e0:10::2".parse().unwrap(),
        "fd7a:115c:a1e0:10::9".parse().unwrap(),
        1420,
    );
    assert!(
        build_icmpv6_packet_too_big("fd7a:115c:a1e0:10::2".parse().unwrap(), &v6, 1380).is_some()
    );
    let _ = VlanMountPrefs::default();
}

#[tokio::test]
async fn live_update_topology_hot_reloads_remote_subnet_without_dropping_packet_io() {
    let seed = generate_seed().unwrap();
    let pubkey = public_key_from_seed(&seed).unwrap();
    let (tap_tx, mut tap_rx) = mpsc::unbounded_channel();
    let dialer = Arc::new(MockDialer {
        mode: Mutex::new(MockMode::EchoHub),
        dials: AtomicUsize::new(0),
        expected_pubkey: pubkey,
        slot_seq: AtomicUsize::new(0),
        server_rx: Mutex::new(Some(tap_tx)),
        inject_tx: Mutex::new(None),
    });
    let mgr = VlanManager::new(dialer.clone(), true, fast_timing());
    mgr.set_peer_seed(Some(seed));
    let initial = make_vlan(
        "hot",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1"],
        vec![],
        vec!["10.10.0.0/24"],
    );
    mgr.update_topology(
        std::slice::from_ref(&initial),
        &[make_endpoint("ep-1")],
        &BTreeMap::new(),
        true,
    );
    let (host_end, router_end) = memory::pair();
    mgr.attach_packet_io("hot", router_end).unwrap();
    wait_for_status(&mgr, "hot", VlanStatusKind::Connected).await;
    assert_eq!(dialer.dials.load(Ordering::SeqCst), 1);

    // Packet to 10.20.0.5 is blocked before remote_subnets includes 10.20.0.0/24.
    let pkt = make_ipv4_udp(
        "100.64.10.2".parse().unwrap(),
        "10.20.0.5".parse().unwrap(),
        48,
        false,
    );
    host_end.inject(&pkt);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(tap_rx.try_recv().is_err());

    // Add 10.20.0.0/24 without changing dial_key: must update in-place without re-dialing.
    let updated = make_vlan(
        "hot",
        "100.64.10.2",
        "fd7a:115c:a1e0:10::2",
        vec!["ep-1"],
        vec![],
        vec!["10.10.0.0/24", "10.20.0.0/24"],
    );
    mgr.update_topology(
        std::slice::from_ref(&updated),
        &[make_endpoint("ep-1")],
        &BTreeMap::new(),
        true,
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    host_end.inject(&pkt);
    let forwarded = tokio::time::timeout(Duration::from_secs(2), tap_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(forwarded, pkt);
    assert_eq!(dialer.dials.load(Ordering::SeqCst), 1);
    mgr.shutdown().await;
}

async fn wait_for_status(mgr: &VlanManager, vlan_id: &str, expected: VlanStatusKind) {
    for _ in 0..100 {
        if mgr
            .statuses()
            .into_iter()
            .any(|s| s.vlan_id == vlan_id && s.status == expected)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {vlan_id} to reach {expected:?}: {:?}",
        mgr.statuses()
    );
}

async fn wait_for_packet(end: &memory::End) -> Vec<u8> {
    for _ in 0..100 {
        let mut drained = end.drain();
        if !drained.is_empty() {
            return drained.remove(0);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for packet on memory PacketIo");
}
