//! End-to-end Hub tests covering `VER-VLAN-HUB-ISOLATION-QUOTA`.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use bytes::Bytes;
use http::{Request, StatusCode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use uuid::Uuid;
use xp_proxy_core::{
    CONTROL_PROTOCOL_VERSION, GenerationManager, MembershipRef, ProxySnapshot, UserSnapshot,
    control::{ListenerSnapshot, RealitySnapshot, XmuxSnapshot},
    control_vlan::{VirtualLanPeerSnapshot, VirtualLanSnapshot},
    vlan_auth::{
        VlanAuthContext, encode_key_b64, generate_seed, public_key_from_seed, random_nonce,
        sign_auth_transcript,
    },
    vlan_wire::{
        ClientHello, ERROR_MEMBERSHIP_BANNED, ERROR_PEER_REVOKED, ERROR_PROTOCOL_ERROR,
        ERROR_VLAN_REMOVED, FRAME_CLIENT_AUTH, FRAME_CLIENT_HELLO, FRAME_ERROR_CLOSE,
        FRAME_L3_PACKET, FRAME_PING, FRAME_PONG, FRAME_SERVER_CHALLENGE, FRAME_SERVER_READY,
        ServerReady, VlanFrame, decode_error_close, decode_ping_pong, decode_server_challenge,
        encode_ping_pong, encode_vlan_frame, read_vlan_frame,
    },
    vless::{encode_tcp_request, encode_vlan_request},
};

use crate::{
    ListenerRuntime, activate_prepared, traffic::TrafficContext, vlan_hub::VlanHubRegistry,
};

const CLUSTER_ID: &str = "cluster-vlan";
const HUB_NODE_ID: &str = "node-hub";
const EP_XHTTP: &str = "ep-xhttp";
const VLAN_A: &str = "vlan-a";
const VLAN_B: &str = "vlan-b";

struct PeerKey {
    seed: [u8; 32],
    public: [u8; 32],
    b64: String,
}

impl PeerKey {
    fn generate() -> Self {
        let seed = generate_seed().expect("seed");
        let public = public_key_from_seed(&seed).expect("pubkey");
        Self {
            b64: encode_key_b64(&public),
            seed,
            public,
        }
    }
}

#[derive(Debug)]
struct H2VlanStream {
    upload: h2::SendStream<Bytes>,
    recv_buf: Vec<u8>,
    body: h2::RecvStream,
}

impl H2VlanStream {
    async fn open_raw(
        client: &mut h2::client::SendRequest<Bytes>,
        header: Vec<u8>,
        pipelined: &[u8],
    ) -> Result<(StatusCode, Self), (StatusCode, Vec<u8>)> {
        let request = Request::builder()
            .method("POST")
            .uri("http://xhttp.test/xp-xhttp")
            .body(())
            .unwrap();
        let (response, mut upload) = client.send_request(request, false).unwrap();
        let mut first = header;
        first.extend_from_slice(pipelined);
        upload.send_data(Bytes::from(first), false).unwrap();
        let response = response.await.unwrap();
        let status = response.status();
        let mut body = response.into_body();
        if status != StatusCode::OK {
            let mut err_body = Vec::new();
            while let Some(Ok(chunk)) = body.data().await {
                err_body.extend_from_slice(&chunk);
            }
            return Err((status, err_body));
        }
        let mut prefix = Vec::new();
        while prefix.len() < 2 {
            let chunk = body.data().await.expect("vless response prefix").unwrap();
            let _ = body.flow_control().release_capacity(chunk.len());
            prefix.extend_from_slice(&chunk);
        }
        assert_eq!(&prefix[..2], &[0, 0]);
        Ok((
            status,
            Self {
                upload,
                recv_buf: prefix[2..].to_vec(),
                body,
            },
        ))
    }

    async fn read_frame(&mut self) -> Option<VlanFrame> {
        let mut reader = BufReaderAdapter {
            buf: &mut self.recv_buf,
            body: &mut self.body,
        };
        read_vlan_frame(&mut reader, 1400).await.unwrap()
    }

    fn send_frame(&mut self, frame_type: u8, src_slot: u32, dst_slot: u32, payload: &[u8]) {
        let bytes = encode_vlan_frame(frame_type, src_slot, dst_slot, payload).unwrap();
        self.upload.send_data(Bytes::from(bytes), false).unwrap();
    }
}

struct BufReaderAdapter<'a> {
    buf: &'a mut Vec<u8>,
    body: &'a mut h2::RecvStream,
}

impl tokio::io::AsyncRead for BufReaderAdapter<'_> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        out: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        while self.buf.is_empty() {
            match std::pin::Pin::new(&mut *self.body).poll_data(cx) {
                std::task::Poll::Ready(Some(Ok(chunk))) => {
                    let _ = self.body.flow_control().release_capacity(chunk.len());
                    self.buf.extend_from_slice(&chunk);
                }
                std::task::Poll::Ready(Some(Err(error))) => {
                    return std::task::Poll::Ready(Err(std::io::Error::other(error.to_string())));
                }
                std::task::Poll::Ready(None) => return std::task::Poll::Ready(Ok(())),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
        let take = self.buf.len().min(out.remaining());
        out.put_slice(&self.buf[..take]);
        self.buf.drain(..take);
        std::task::Poll::Ready(Ok(()))
    }
}

fn hello_bytes(vlan_id: &str, key: &PeerKey, client_nonce: [u8; 32]) -> Vec<u8> {
    let hello = ClientHello {
        vlan_id: vlan_id.into(),
        peer_public_key: key.public,
        client_nonce,
    };
    encode_vlan_frame(FRAME_CLIENT_HELLO, 0, 0, &hello.encode().unwrap()).unwrap()
}

fn make_auth_sig(
    endpoint_id: &str,
    vlan_id: &str,
    user_id: &str,
    key: &PeerKey,
    sign_seed: &[u8; 32],
    client_nonce: [u8; 32],
    server_nonce: [u8; 32],
) -> [u8; 64] {
    let ctx = VlanAuthContext {
        cluster_id: CLUSTER_ID,
        hub_node_id: HUB_NODE_ID,
        endpoint_id,
        vlan_id,
        user_id,
        peer_public_key: &key.public,
        client_nonce: &client_nonce,
        server_nonce: &server_nonce,
    };
    sign_auth_transcript(sign_seed, &ctx).unwrap()
}

async fn handshake_h2(
    client: &mut h2::client::SendRequest<Bytes>,
    uuid: Uuid,
    user_id: &str,
    vlan_id: &str,
    key: &PeerKey,
) -> (H2VlanStream, ServerReady) {
    let cn = random_nonce().unwrap();
    let vless = encode_vlan_request(uuid, vlan_id, &[]).unwrap();
    let hello = hello_bytes(vlan_id, key, cn);
    let (_, mut stream) = H2VlanStream::open_raw(client, vless, &hello)
        .await
        .expect("outer VLESS 0x04 accepted");
    let chal = stream.read_frame().await.expect("SERVER_CHALLENGE");
    assert_eq!(chal.frame_type, FRAME_SERVER_CHALLENGE);
    let sn = decode_server_challenge(&chal.payload).unwrap();
    let sig = make_auth_sig(EP_XHTTP, vlan_id, user_id, key, &key.seed, cn, sn);
    stream.send_frame(FRAME_CLIENT_AUTH, 0, 0, &sig);
    let ready = stream.read_frame().await.expect("SERVER_READY");
    assert_eq!(ready.frame_type, FRAME_SERVER_READY);
    (stream, ServerReady::decode(&ready.payload).unwrap())
}

fn ipv4_packet(src: Ipv4Addr, dst: Ipv4Addr, total_len: usize) -> Vec<u8> {
    let mut pkt = vec![0x42u8; total_len];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[9] = 17;
    pkt[12..16].copy_from_slice(&src.octets());
    pkt[16..20].copy_from_slice(&dst.octets());
    pkt
}

fn ipv6_packet(src: Ipv6Addr, dst: Ipv6Addr, total_len: usize) -> Vec<u8> {
    let mut pkt = vec![0x6bu8; total_len];
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&((total_len - 40) as u16).to_be_bytes());
    pkt[6] = 17;
    pkt[8..24].copy_from_slice(&src.octets());
    pkt[24..40].copy_from_slice(&dst.octets());
    pkt
}

fn make_snapshot(
    generation: u64,
    xhttp_bind: SocketAddr,
    users: Vec<UserSnapshot>,
    memberships: Vec<MembershipRef>,
    virtual_lans: Vec<VirtualLanSnapshot>,
) -> ProxySnapshot {
    ProxySnapshot {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        generation,
        listeners: vec![ListenerSnapshot::VlessXhttp {
            bind: xhttp_bind.to_string(),
            endpoint_id: EP_XHTTP.into(),
            path: "/xp-xhttp".into(),
            reality: RealitySnapshot {
                dest: "127.0.0.1:1".into(),
                server_names: vec!["example.test".into()],
                short_ids: vec!["0123456789abcdef".into()],
                private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            },
            reality_tls_target: None,
            xmux: XmuxSnapshot {
                max_concurrency: 1,
                ..XmuxSnapshot::default()
            },
            fallbacks: Vec::new(),
        }],
        users,
        memberships,
        managed_tls_fallback_ready: None,
        managed_tls_fallback_reason: None,
        cluster_id: CLUSTER_ID.into(),
        node_id: HUB_NODE_ID.into(),
        virtual_lans,
    }
}

fn member_totals(traffic: &TrafficContext, user_id: &str, endpoint_id: &str) -> (u64, u64) {
    traffic
        .membership_stats()
        .into_iter()
        .find(|s| s.user_id == user_id && s.endpoint_id == endpoint_id)
        .map(|s| (s.uplink_total, s.downlink_total))
        .unwrap_or((0, 0))
}

async fn connect_h2(
    addr: SocketAddr,
) -> (h2::client::SendRequest<Bytes>, tokio::task::JoinHandle<()>) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (sender, conn) = h2::client::handshake(tcp).await.unwrap();
    let task = tokio::spawn(async move {
        let _ = conn.await;
    });
    (sender, task)
}

fn peer_snap(id: &str, user: &str, key: &PeerKey, v4: &str, v6: &str) -> VirtualLanPeerSnapshot {
    VirtualLanPeerSnapshot {
        peer_id: id.into(),
        user_id: user.into(),
        public_key: key.b64.clone(),
        virtual_ipv4: Some(v4.into()),
        virtual_ipv6: Some(v6.into()),
        exported_subnets: Vec::new(),
    }
}

fn user_snap(uuid: Uuid, user_id: &str, hy2_pw: Option<&str>) -> UserSnapshot {
    UserSnapshot {
        uuid: uuid.to_string(),
        user_id: user_id.into(),
        ss2022_psk_b64: None,
        hysteria2_password: hy2_pw.map(Into::into),
    }
}

struct TestPeerIds {
    ua: Uuid,
    ub: Uuid,
    uc: Uuid,
    ka: PeerKey,
    kb: PeerKey,
    kc: PeerKey,
}

impl TestPeerIds {
    fn generate() -> Self {
        Self {
            ua: Uuid::new_v4(),
            ub: Uuid::new_v4(),
            uc: Uuid::new_v4(),
            ka: PeerKey::generate(),
            kb: PeerKey::generate(),
            kc: PeerKey::generate(),
        }
    }
}

fn two_vlan_snapshot(generation: u64, bind: SocketAddr, peers: &TestPeerIds) -> ProxySnapshot {
    make_snapshot(
        generation,
        bind,
        vec![
            user_snap(peers.ua, "user-a", None),
            user_snap(peers.ub, "user-b", None),
            user_snap(peers.uc, "user-c", None),
        ],
        vec![
            MembershipRef {
                user_id: "user-a".into(),
                endpoint_id: EP_XHTTP.into(),
            },
            MembershipRef {
                user_id: "user-b".into(),
                endpoint_id: EP_XHTTP.into(),
            },
            MembershipRef {
                user_id: "user-c".into(),
                endpoint_id: EP_XHTTP.into(),
            },
        ],
        vec![
            VirtualLanSnapshot {
                vlan_id: VLAN_A.into(),
                virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
                virtual_ipv6_cidr: Some("fd00:10::/64".into()),
                payload_mtu: 1380,
                peers: vec![
                    peer_snap("pa", "user-a", &peers.ka, "100.64.10.1", "fd00:10::1"),
                    peer_snap("pb", "user-b", &peers.kb, "100.64.10.2", "fd00:10::2"),
                ],
            },
            VirtualLanSnapshot {
                vlan_id: VLAN_B.into(),
                virtual_ipv4_cidr: Some("100.64.20.0/24".into()),
                virtual_ipv6_cidr: Some("fd00:20::/64".into()),
                payload_mtu: 1380,
                peers: vec![peer_snap(
                    "pc",
                    "user-c",
                    &peers.kc,
                    "100.64.20.1",
                    "fd00:20::1",
                )],
            },
        ],
    )
}

#[tokio::test]
async fn vless_xhttp_vlan_relay_isolation_rpf_accounting_and_max_concurrency_1() {
    timeout(Duration::from_secs(10), async {
        let port_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = port_probe.local_addr().unwrap();
        drop(port_probe);

        let peers = TestPeerIds::generate();
        let (ua, ub, uc) = (peers.ua, peers.ub, peers.uc);
        let (ka, kb, kc) = (&peers.ka, &peers.kb, &peers.kc);

        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(TrafficContext::fresh());
        let vlan_hub = Arc::new(VlanHubRegistry::new());
        manager.prepare(two_vlan_snapshot(1, bind, &peers)).unwrap();
        activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
            .await
            .unwrap();

        let (mut c_a, t_a) = connect_h2(bind).await;
        let (mut c_b, t_b) = connect_h2(bind).await;
        let (mut c_c, t_c) = connect_h2(bind).await;

        let (mut s_a, ready_a) = handshake_h2(&mut c_a, ua, "user-a", VLAN_A, ka).await;
        let (mut s_b, ready_b) = handshake_h2(&mut c_b, ub, "user-b", VLAN_A, kb).await;
        let (mut s_c, _ready_c) = handshake_h2(&mut c_c, uc, "user-c", VLAN_B, kc).await;
        assert_eq!(ready_a.payload_mtu, 1380);

        // Unauthorized UUID is rejected with HTTP 400 and no [0x00, 0x00].
        let (status, _) = H2VlanStream::open_raw(
            &mut c_a,
            encode_vlan_request(Uuid::new_v4(), VLAN_A, &[]).unwrap(),
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Outer/inner vlan_id mismatch yields ERROR_CLOSE(protocol_error).
        let (_, mut bad_vlan) = H2VlanStream::open_raw(
            &mut c_a,
            encode_vlan_request(ua, VLAN_A, &[]).unwrap(),
            &hello_bytes(VLAN_B, ka, random_nonce().unwrap()),
        )
        .await
        .unwrap();
        let err = bad_vlan.read_frame().await.unwrap();
        assert_eq!(err.frame_type, FRAME_ERROR_CLOSE);
        assert_eq!(
            decode_error_close(&err.payload).unwrap(),
            ERROR_PROTOCOL_ERROR
        );

        // Wrong Ed25519 signature yields ERROR_CLOSE(protocol_error).
        let cn = random_nonce().unwrap();
        let (_, mut bad_sig) = H2VlanStream::open_raw(
            &mut c_a,
            encode_vlan_request(ua, VLAN_A, &[]).unwrap(),
            &hello_bytes(VLAN_A, ka, cn),
        )
        .await
        .unwrap();
        let chal = bad_sig.read_frame().await.unwrap();
        let sn = decode_server_challenge(&chal.payload).unwrap();
        let wrong_sig = make_auth_sig(EP_XHTTP, VLAN_A, "user-a", ka, &kb.seed, cn, sn);
        bad_sig.send_frame(FRAME_CLIENT_AUTH, 0, 0, &wrong_sig);
        let err = bad_sig.read_frame().await.unwrap();
        assert_eq!(err.frame_type, FRAME_ERROR_CLOSE);
        assert_eq!(
            decode_error_close(&err.payload).unwrap(),
            ERROR_PROTOCOL_ERROR
        );

        // max_concurrency: 1 must not starve a normal TCP proxy stream on Peer A's H2 conn.
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let (mut sock, _) = echo.accept().await.unwrap();
            let mut buf = [0u8; 5];
            sock.read_exact(&mut buf).await.unwrap();
            sock.write_all(&buf).await.unwrap();
        });
        let tcp_req = Request::builder()
            .method("POST")
            .uri("http://xhttp.test/xp-xhttp")
            .body(())
            .unwrap();
        let (tcp_resp, mut tcp_up) = c_a.send_request(tcp_req, false).unwrap();
        let mut payload = encode_tcp_request(ua, ("127.0.0.1", echo_addr.port()), &[]).unwrap();
        payload.extend_from_slice(b"hello");
        tcp_up.send_data(Bytes::from(payload), true).unwrap();
        let mut tcp_resp = tcp_resp.await.unwrap();
        assert_eq!(tcp_resp.status(), StatusCode::OK);
        let mut echoed = Vec::new();
        while let Some(chunk) = tcp_resp.body_mut().data().await {
            echoed.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(echoed, b"\x00\x00hello");
        echo_task.await.unwrap();

        // PING/PONG echoes the 8-byte u64 token and bills zero bytes.
        s_a.send_frame(FRAME_PING, 0, 0, &encode_ping_pong(0x1122_3344_5566_7788));
        let pong = s_a.read_frame().await.unwrap();
        assert_eq!(pong.frame_type, FRAME_PONG);
        assert_eq!(
            decode_ping_pong(&pong.payload).unwrap(),
            0x1122_3344_5566_7788
        );

        // RPF spoof, cross-VLAN, public escape and malformed IPv4 length must all drop.
        let spoof = ipv4_packet(
            "100.64.10.99".parse().unwrap(),
            "100.64.10.2".parse().unwrap(),
            40,
        );
        s_a.send_frame(FRAME_L3_PACKET, 999, 888, &spoof);
        let cross = ipv4_packet(
            "100.64.10.1".parse().unwrap(),
            "100.64.20.1".parse().unwrap(),
            40,
        );
        s_a.send_frame(FRAME_L3_PACKET, 0, 0, &cross);
        let escape = ipv4_packet(
            "100.64.10.1".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
            40,
        );
        s_a.send_frame(FRAME_L3_PACKET, 0, 0, &escape);
        let mut malformed = ipv4_packet(
            "100.64.10.1".parse().unwrap(),
            "100.64.10.2".parse().unwrap(),
            40,
        );
        malformed[3] = 39;
        s_a.send_frame(FRAME_L3_PACKET, 0, 0, &malformed);

        // Full 1380-byte IPv6 packet reaches Peer B with Hub-overwritten slots.
        let v6 = ipv6_packet(
            "fd00:10::1".parse().unwrap(),
            "fd00:10::2".parse().unwrap(),
            1380,
        );
        s_a.send_frame(FRAME_L3_PACKET, 999, 888, &v6);
        let delivered = s_b.read_frame().await.unwrap();
        assert_eq!(delivered.frame_type, FRAME_L3_PACKET);
        assert_eq!(delivered.src_peer_slot, ready_a.assigned_peer_slot_id);
        assert_eq!(delivered.dst_peer_slot, ready_b.assigned_peer_slot_id);
        assert_eq!(delivered.payload.as_ref(), v6.as_slice());

        // Peer C in VLAN_B must have received nothing.
        s_c.send_frame(FRAME_PING, 0, 0, &encode_ping_pong(7));
        let c_pong = s_c.read_frame().await.unwrap();
        assert_eq!(c_pong.frame_type, FRAME_PONG);
        assert_eq!(decode_ping_pong(&c_pong.payload).unwrap(), 7);

        assert!(vlan_hub.metrics().rpf_dropped.load(Ordering::Relaxed) >= 1);
        assert!(vlan_hub.metrics().no_route_dropped.load(Ordering::Relaxed) >= 2);
        assert!(vlan_hub.metrics().malformed_dropped.load(Ordering::Relaxed) >= 1);
        // user-a also carries the 5-byte "hello" TCP echo stream from max_concurrency: 1 above.
        assert_eq!(member_totals(&traffic, "user-a", EP_XHTTP), (1385, 5));
        assert_eq!(member_totals(&traffic, "user-b", EP_XHTTP), (0, 1380));

        t_a.abort();
        t_b.abort();
        t_c.abort();
        assert!(runtime.stop_all().await);
    })
    .await
    .expect("VLESS XHTTP VLAN relay test timed out");
}

#[tokio::test]
async fn vless_xhttp_vlan_drop_oldest_isolates_slow_peer_and_excludes_dropped_bytes() {
    timeout(Duration::from_secs(10), async {
        let port_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = port_probe.local_addr().unwrap();
        drop(port_probe);

        let peers = TestPeerIds::generate();
        let (ua, uc) = (peers.ua, peers.uc);
        let (ka, kb, kc) = (&peers.ka, &peers.kb, &peers.kc);

        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(TrafficContext::fresh());
        let vlan_hub = Arc::new(VlanHubRegistry::new());
        manager.prepare(two_vlan_snapshot(1, bind, &peers)).unwrap();
        activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
            .await
            .unwrap();

        let (mut c_a, t_a) = connect_h2(bind).await;
        let (mut c_c, t_c) = connect_h2(bind).await;
        let (mut s_a, _) = handshake_h2(&mut c_a, ua, "user-a", VLAN_A, ka).await;
        let (mut s_c, _) = handshake_h2(&mut c_c, uc, "user-c", VLAN_B, kc).await;

        // Register a live Peer B handle without draining its queue so drop-oldest fires.
        let reg_b = vlan_hub
            .register_session(VLAN_A, kb.public, "user-b", EP_XHTTP)
            .unwrap();
        let total_sent = 300usize;
        let pkt_len = 100usize;
        for _ in 0..total_sent {
            let pkt = ipv4_packet(
                "100.64.10.1".parse().unwrap(),
                "100.64.10.2".parse().unwrap(),
                pkt_len,
            );
            s_a.send_frame(FRAME_L3_PACKET, 0, 0, &pkt);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(vlan_hub.metrics().queue_drop_oldest.load(Ordering::Relaxed) >= 44);
        assert_eq!(member_totals(&traffic, "user-a", EP_XHTTP), (0, 0));
        assert_eq!(member_totals(&traffic, "user-b", EP_XHTTP), (0, 0));

        // Peer C stays responsive.
        s_c.send_frame(FRAME_PING, 0, 0, &encode_ping_pong(42));
        let pong = s_c.read_frame().await.unwrap();
        assert_eq!(pong.frame_type, FRAME_PONG);

        // Drain Peer B queue cleanly.
        let reg_b_id = reg_b.session_id;
        drop(reg_b);
        vlan_hub.unregister_session(VLAN_A, &kb.public, reg_b_id);
        t_a.abort();
        t_c.abort();
        assert!(runtime.stop_all().await);
    })
    .await
    .expect("drop-oldest test timed out");
}

#[tokio::test]
async fn vless_xhttp_vlan_committed_arcswap_rollback_and_active_close() {
    timeout(Duration::from_secs(10), async {
        let port_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = port_probe.local_addr().unwrap();
        drop(port_probe);

        let peers = TestPeerIds::generate();
        let (ua, ub, uc) = (peers.ua, peers.ub, peers.uc);
        let u_uncommitted = Uuid::new_v4();
        let (ka, kb, kc) = (&peers.ka, &peers.kb, &peers.kc);

        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(TrafficContext::fresh());
        let vlan_hub = Arc::new(VlanHubRegistry::new());
        manager.prepare(two_vlan_snapshot(1, bind, &peers)).unwrap();
        activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
            .await
            .unwrap();

        let (mut c_a, t_a) = connect_h2(bind).await;
        let (mut c_b, t_b) = connect_h2(bind).await;
        let (mut c_c, t_c) = connect_h2(bind).await;
        let (mut s_a, _) = handshake_h2(&mut c_a, ua, "user-a", VLAN_A, ka).await;
        let (mut s_b, _) = handshake_h2(&mut c_b, ub, "user-b", VLAN_A, kb).await;
        let (mut s_c, _) = handshake_h2(&mut c_c, uc, "user-c", VLAN_B, kc).await;

        // Failed candidate activation (occupied port) must roll back without kicking live sessions
        // or admitting the uncommitted user via ArcSwap.
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut failing = two_vlan_snapshot(2, bind, &peers);
        failing.users.push(user_snap(u_uncommitted, "user-x", None));
        failing.memberships.push(MembershipRef {
            user_id: "user-x".into(),
            endpoint_id: EP_XHTTP.into(),
        });
        failing.listeners.push(ListenerSnapshot::VlessXhttp {
            bind: occupied.local_addr().unwrap().to_string(),
            endpoint_id: "ep-conflict".into(),
            path: "/xp-xhttp".into(),
            reality: RealitySnapshot {
                dest: "127.0.0.1:1".into(),
                server_names: vec!["example.test".into()],
                short_ids: vec!["0123456789abcdef".into()],
                private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            },
            reality_tls_target: None,
            xmux: XmuxSnapshot::default(),
            fallbacks: Vec::new(),
        });
        manager.prepare(failing).unwrap();
        assert!(
            activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
                .await
                .is_err()
        );
        assert!(
            vlan_hub
                .authorize_vless_outer(&u_uncommitted, EP_XHTTP)
                .is_none()
        );
        s_a.send_frame(FRAME_PING, 0, 0, &encode_ping_pong(101));
        assert_eq!(s_a.read_frame().await.unwrap().frame_type, FRAME_PONG);

        // Committed snapshot: ban user-a, revoke peer-b, remove vlan-b.
        let mut gen3 = two_vlan_snapshot(3, bind, &peers);
        gen3.memberships.retain(|m| m.user_id != "user-a");
        gen3.virtual_lans[0].peers.retain(|p| p.peer_id != "pb");
        gen3.virtual_lans.retain(|v| v.vlan_id != VLAN_B);
        manager.prepare(gen3).unwrap();
        activate_prepared(&manager, &runtime, &traffic, &vlan_hub)
            .await
            .unwrap();

        let err_a = s_a.read_frame().await.unwrap();
        assert_eq!(err_a.frame_type, FRAME_ERROR_CLOSE);
        assert_eq!(
            decode_error_close(&err_a.payload).unwrap(),
            ERROR_MEMBERSHIP_BANNED
        );
        let err_b = s_b.read_frame().await.unwrap();
        assert_eq!(err_b.frame_type, FRAME_ERROR_CLOSE);
        assert_eq!(
            decode_error_close(&err_b.payload).unwrap(),
            ERROR_PEER_REVOKED
        );
        let err_c = s_c.read_frame().await.unwrap();
        assert_eq!(err_c.frame_type, FRAME_ERROR_CLOSE);
        assert_eq!(
            decode_error_close(&err_c.payload).unwrap(),
            ERROR_VLAN_REMOVED
        );

        // New VLESS 0x04 from banned user-a fails outer auth with HTTP 400.
        let (status, _) =
            H2VlanStream::open_raw(&mut c_a, encode_vlan_request(ua, VLAN_A, &[]).unwrap(), &[])
                .await
                .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);

        t_a.abort();
        t_b.abort();
        t_c.abort();
        assert!(runtime.stop_all().await);
    })
    .await
    .expect("commit/rollback lifecycle test timed out");
}

#[path = "vlan_hy2_tests.rs"]
mod hy2_tests;
