//! L1 protocol harness and L3 native-stack attribution for SS2022 (REQ-SS2022-060/061).
//!
//! L1 drives a real `xp-proxy` process with the reference `shadowsocks` client and the
//! in-repo core client, covering authenticated TCP/UDP echo, per-membership
//! attribution, replay, wrong credentials and probe-routing negatives.
//!
//! L3 publishes the snapshot through `xp::native_proxy_supervisor::build_snapshot`
//! with `XP_NATIVE_PROXY_ENABLED=1` (the same builder reconcile uses), activates it
//! over the real control socket, and reads the counters through XP's real sampling
//! path. Only Raft/reconcile and generation persistence are replaced.
//!
//! Every test needs the `xp-proxy` binary, so all are `#[ignore]` by default:
//!
//! ```sh
//! cargo build -p xp-proxy
//! cargo test --test ss2022_e2e -- --ignored --test-threads=1
//! ```

#[path = "support/ss2022_harness.rs"]
mod harness;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{sleep, timeout},
};
use xp::{
    credentials,
    domain::{Endpoint, EndpointKind, User, UserPriorityTier, UserQuotaReset},
    protocol::{Ss2022EndpointMeta, ss2022_password},
    state::NodeUserEndpointMembership,
};
use xp_proxy_core::{
    ListenerSnapshot,
    ss2022::{ClientConfig, SsAddress, connect_tcp},
};

use harness::{
    ENDPOINT_ID, ProxyFixture, REPLY_WAIT, assert_no_response, assert_reference_tcp_rejected,
    captured_handshake, free_ss_port, handshake_with_first_byte, password, psk_b64, psk_bytes,
    read_after_sending, reference_tcp_roundtrip, reference_tcp_roundtrip_in_chunks,
    reference_udp_roundtrip, snapshot_v3, spawn_greeting_target, spawn_tcp_echo, spawn_udp_echo,
};

const CLUSTER_CA_KEY: &str = "xp-e2e-cluster-key";
/// Payload the attribution test writes in bounded pieces.
///
/// 256 KiB crosses many 8 KiB chunk boundaries while keeping the roundtrip well
/// inside `REPLY_WAIT`; the 1 MiB single-write and streamed sessions are covered
/// by their own tests.
const ATTRIBUTION_PAYLOAD: usize = 256 * 1024;
/// Write size that stays inside every implementation's per-chunk bound.
const SAFE_CHUNK: usize = 8 * 1024;
const MIB: usize = 1024 * 1024;

struct L1Fixture {
    proxy: ProxyFixture,
    server_psk: String,
    user1_psk: String,
    non_member_psk: String,
}

impl L1Fixture {
    fn user1_password(&self) -> String {
        password(&self.server_psk, &self.user1_psk)
    }

    fn user1_client(&self) -> ClientConfig {
        ClientConfig {
            server_psk: psk_bytes(&self.server_psk),
            user_psk: psk_bytes(&self.user1_psk),
        }
    }
}

async fn l1_fixture() -> L1Fixture {
    let port = free_ss_port().await;
    let server_psk = psk_b64();
    let user1_psk = psk_b64();
    let user2_psk = psk_b64();
    let non_member_psk = psk_b64();
    let users = vec![
        ("ss2022-user-1".to_string(), Some(user1_psk.clone())),
        ("ss2022-user-2".to_string(), Some(user2_psk.clone())),
        ("ss2022-user-3".to_string(), Some(non_member_psk.clone())),
    ];
    let memberships = vec![
        ("ss2022-user-1".to_string(), ENDPOINT_ID.to_string()),
        ("ss2022-user-2".to_string(), ENDPOINT_ID.to_string()),
    ];
    let snapshot = snapshot_v3(port, &server_psk, &users, &memberships);
    L1Fixture {
        proxy: ProxyFixture::start(snapshot).await,
        server_psk,
        user1_psk,
        non_member_psk,
    }
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn reference_client_tcp_echoes_one_mib_through_the_native_listener() {
    let fixture = l1_fixture().await;
    let (target, echo) = spawn_tcp_echo();
    let payload = vec![0x5Au8; MIB];
    timeout(
        REPLY_WAIT * 4,
        reference_tcp_roundtrip(
            fixture.proxy.addr(),
            &fixture.user1_password(),
            target,
            &payload,
        ),
    )
    .await
    .expect("reference TCP roundtrip timed out")
    .unwrap_or_else(|error| {
        std::thread::sleep(Duration::from_millis(500));
        panic!("{error}: {}", fixture.proxy.diagnostics())
    });
    echo.abort();
}

/// The same 1 MiB echo, written in pieces every implementation accepts.
///
/// This is the shape a real relay produces: multi-chunk request streaming,
/// together with the listener's response reassembly across its read window, is
/// accepted end to end.
#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn reference_client_streams_one_mib_in_bounded_writes() {
    let fixture = l1_fixture().await;
    let (target, echo) = spawn_tcp_echo();
    let payload = vec![0x5Au8; MIB];
    let user1_password = fixture.user1_password();
    let roundtrip = reference_tcp_roundtrip_in_chunks(
        fixture.proxy.addr(),
        &user1_password,
        target,
        &payload,
        SAFE_CHUNK,
    );
    timeout(REPLY_WAIT * 4, roundtrip)
        .await
        .expect("reference TCP roundtrip timed out")
        .unwrap_or_else(|error| {
            std::thread::sleep(Duration::from_millis(300));
            panic!("{error}: {}", fixture.proxy.diagnostics())
        });
    echo.abort();
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn reference_client_udp_echoes_through_the_native_listener() {
    let fixture = l1_fixture().await;
    let (target, echo) = spawn_udp_echo().await;
    let payload = b"ss2022 udp echo through xp-proxy";
    timeout(
        REPLY_WAIT,
        reference_udp_roundtrip(
            fixture.proxy.addr(),
            &fixture.user1_password(),
            target,
            payload,
        ),
    )
    .await
    .expect("reference UDP roundtrip timed out")
    .expect("reference UDP roundtrip");
    echo.abort();
}

/// VER-SS2022-040: a quota ban is a membership removal, so the listener must
/// re-derive its authorized set per generation and fail closed.
///
/// Generation 1 authorizes users A and B, and a real client for A is charged for a
/// completed echo. Generation 2 keeps both credentials but only B's membership -
/// exactly what a quota ban or grant removal publishes - so A's next handshake
/// gets zero response bytes while B still connects.
#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn membership_removal_after_quota_ban_fails_closed() {
    let port = free_ss_port().await;
    let server_psk = psk_b64();
    let user_a_psk = psk_b64();
    let user_b_psk = psk_b64();
    let users = vec![
        ("ss2022-user-a".to_string(), Some(user_a_psk.clone())),
        ("ss2022-user-b".to_string(), Some(user_b_psk.clone())),
    ];
    let memberships = vec![
        ("ss2022-user-a".to_string(), ENDPOINT_ID.to_string()),
        ("ss2022-user-b".to_string(), ENDPOINT_ID.to_string()),
    ];
    let proxy = ProxyFixture::start(snapshot_v3(port, &server_psk, &users, &memberships)).await;
    let (target, echo) = spawn_tcp_echo();

    let payload = b"ss2022 quota-ban echo through the native listener";
    timeout(
        REPLY_WAIT,
        reference_tcp_roundtrip(
            proxy.addr(),
            &password(&server_psk, &user_a_psk),
            target,
            payload,
        ),
    )
    .await
    .expect("reference TCP roundtrip timed out")
    .expect("generation 1 authorizes user A");

    let expected = payload.len() as u64;
    let mut charged = false;
    for _ in 0..100 {
        let stats = proxy.traffic_stats().await;
        if stats.iter().any(|stats| {
            stats.user_id == "ss2022-user-a"
                && stats.uplink_total >= expected
                && stats.downlink_total >= expected
        }) {
            charged = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(
        charged,
        "the generation-1 membership is charged for a completed echo: {}",
        proxy.diagnostics()
    );

    // Generation 2: same listener and credentials, A's membership removed.
    let after_ban = vec![("ss2022-user-b".to_string(), ENDPOINT_ID.to_string())];
    let mut banned = snapshot_v3(port, &server_psk, &users, &after_ban);
    banned.generation = 2;
    timeout(
        REPLY_WAIT,
        xp::native_proxy_supervisor::publish_snapshot(proxy.socket(), banned),
    )
    .await
    .expect("generation-2 publication timed out")
    .expect("generation 2 activates");

    let client_a = ClientConfig {
        server_psk: psk_bytes(&server_psk),
        user_psk: psk_bytes(&user_a_psk),
    };
    let handshake = captured_handshake(&client_a, target).await;
    assert_no_response(proxy.addr(), &handshake).await;

    timeout(
        REPLY_WAIT,
        reference_tcp_roundtrip(
            proxy.addr(),
            &password(&server_psk, &user_b_psk),
            target,
            b"ss2022 remaining member echo",
        ),
    )
    .await
    .expect("remaining member roundtrip timed out")
    .expect("user B still connects after A's membership is removed");
    echo.abort();
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn native_listener_charges_tcp_bytes_to_the_authenticated_membership() {
    let fixture = l1_fixture().await;
    let (target, echo) = spawn_tcp_echo();

    let before = fixture.proxy.traffic_stats().await;
    assert_eq!(
        before.len(),
        2,
        "the snapshot's two memberships must both be named, zero counters included: {before:?}"
    );
    assert!(
        before
            .iter()
            .all(|stats| stats.uplink_total == 0 && stats.downlink_total == 0),
        "a fresh generation starts at zero: {before:?}"
    );

    let payload = vec![0x33u8; ATTRIBUTION_PAYLOAD];
    let user1_password = fixture.user1_password();
    let roundtrip = reference_tcp_roundtrip_in_chunks(
        fixture.proxy.addr(),
        &user1_password,
        target,
        &payload,
        SAFE_CHUNK,
    );
    timeout(REPLY_WAIT * 4, roundtrip)
        .await
        .expect("reference TCP roundtrip timed out")
        .unwrap_or_else(|error| {
            std::thread::sleep(Duration::from_millis(500));
            panic!("{error}: {}", fixture.proxy.diagnostics())
        });

    let expected = ATTRIBUTION_PAYLOAD as u64;
    let mut charged = None;
    for _ in 0..100 {
        let stats = fixture.proxy.traffic_stats().await;
        let user1 = stats.iter().find(|stats| stats.user_id == "ss2022-user-1");
        if let Some(user1) = user1
            && user1.uplink_total >= expected
            && user1.downlink_total >= expected
        {
            charged = Some((user1.clone(), stats));
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    let (user1, stats) =
        charged.expect("counters reflect the completed session inside five seconds");
    assert_eq!(
        (
            user1.endpoint_id.as_str(),
            user1.uplink_total,
            user1.downlink_total
        ),
        (ENDPOINT_ID, expected, expected),
        "an echo session moves exactly the payload in both directions"
    );
    let user2 = stats
        .iter()
        .find(|stats| stats.user_id == "ss2022-user-2")
        .expect("the second membership stays named");
    assert_eq!(
        (user2.uplink_total, user2.downlink_total),
        (0, 0),
        "bytes must never be charged to another membership"
    );
    echo.abort();
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn wrong_server_psk_unknown_user_and_non_member_are_rejected_silently() {
    let fixture = l1_fixture().await;
    let (target, echo) = spawn_tcp_echo();
    let address = fixture.proxy.addr();

    let cases = [
        (
            "wrong endpoint PSK",
            password(&psk_b64(), &fixture.user1_psk),
        ),
        (
            "unknown user PSK",
            password(&fixture.server_psk, &psk_b64()),
        ),
        (
            "valid user PSK without a membership on this endpoint",
            password(&fixture.server_psk, &fixture.non_member_psk),
        ),
    ];
    for (name, candidate) in cases {
        assert_reference_tcp_rejected(address, &candidate, target).await;
        eprintln!("rejected as expected: {name}");
    }

    let stats = fixture.proxy.traffic_stats().await;
    assert!(
        stats
            .iter()
            .all(|stats| stats.uplink_total == 0 && stats.downlink_total == 0),
        "a rejected handshake must not create membership counters: {stats:?}"
    );
    echo.abort();
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn captured_handshake_replay_is_rejected() {
    let fixture = l1_fixture().await;
    let (target, greeting) = spawn_greeting_target();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let stream = TcpStream::connect(fixture.proxy.addr())
        .await
        .expect("connect for the first authenticated session");
    let mut first = timeout(
        REPLY_WAIT,
        connect_tcp(
            RecordingStream::new(stream, Arc::clone(&recorded)),
            &fixture.user1_client(),
            &SsAddress::Ip(target),
        ),
    )
    .await
    .expect("the first authenticated session timed out")
    .expect("the first handshake is accepted");
    // Reading the plaintext greeting proves the first handshake was processed and
    // accepted (the server dialed the target) before the replay probe is sent, with
    // no arbitrary sleep in between.
    let mut greeting_bytes = vec![0u8; "ss2022-routing-ok".len()];
    timeout(REPLY_WAIT, first.read_exact(&mut greeting_bytes))
        .await
        .expect("the first session was not routed before the replay probe")
        .expect("read the greeting target response");
    assert_eq!(greeting_bytes, b"ss2022-routing-ok");
    drop(first);

    let handshake = recorded.lock().expect("handshake recording lock").clone();
    assert!(
        !handshake.is_empty(),
        "the first session's handshake bytes must be recorded"
    );
    assert_no_response(fixture.proxy.addr(), &handshake).await;
    greeting.abort();
}

/// Wraps a stream and records every byte the SS2022 client writes into it, so the
/// live handshake can be replayed verbatim after the server accepted it.
struct RecordingStream<S> {
    inner: S,
    written: Arc<Mutex<Vec<u8>>>,
}

impl<S> RecordingStream<S> {
    fn new(inner: S, written: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { inner, written }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for RecordingStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for RecordingStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                this.written
                    .lock()
                    .expect("handshake recording lock")
                    .extend_from_slice(&buf[..written]);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn salt_prefixes_that_look_like_other_protocols_are_still_served() {
    let fixture = l1_fixture().await;
    let (target, echo) = spawn_greeting_target();
    let client = fixture.user1_client();

    // 0x16 is a TLS handshake byte, 'P' starts the HTTP/2 preface, 'G' starts an HTTP
    // method. A random salt may begin with any of them.
    for first_byte in [0x16u8, b'P', b'G'] {
        let handshake = handshake_with_first_byte(&client, target, first_byte).await;
        let reply = timeout(
            REPLY_WAIT,
            read_after_sending(fixture.proxy.addr(), &handshake),
        )
        .await
        .unwrap_or_else(|_| panic!("salt prefix {first_byte:#04x} was not served in time"))
        .unwrap_or_else(|error| panic!("salt prefix {first_byte:#04x} failed: {error}"));
        assert!(
            !reply.is_empty(),
            "salt prefix {first_byte:#04x} was silently dropped instead of served"
        );
    }
    echo.abort();
}

#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn plain_http_and_tls_probes_receive_no_response() {
    let fixture = l1_fixture().await;
    let probes: [&[u8]; 3] = [
        b"\x16\x03\x01\x02\x00",
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
        b"GET / HTTP/1.1\r\n\r\n",
    ];
    for probe in probes {
        let mut bytes = probe.to_vec();
        // A decodable-looking salt but no valid EIH: the listener must drop the
        // connection without entering TLS, h2 or the HTTP fallback path.
        bytes.resize(256, 0x5A);
        assert_no_response(fixture.proxy.addr(), &bytes).await;
    }
}

/// L3: XP's own snapshot builder publishes the SS2022 listener, real client traffic
/// flows, and XP's own stats reader observes the membership bytes.
#[tokio::test]
#[ignore = "requires xp-proxy; run via scripts/e2e/run-ss2022-interop.sh"]
async fn xp_published_snapshot_attributes_traffic_through_the_native_proxy() {
    let _env = EnvGuard::set("XP_NATIVE_PROXY_ENABLED", "1");
    let port = free_ss_port().await;
    let user_id = xp_test_fixtures::primary_user_id();
    let node_id = xp_test_fixtures::primary_node_id();
    let endpoint = Endpoint {
        endpoint_id: xp_test_fixtures::subscription_endpoint_e4().to_string(),
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        tag: xp_test_fixtures::endpoint_tag_fixture161().to_string(),
        kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
        port,
        meta: xp_test_fixtures::endpoint_ss_meta().clone(),
    };
    let endpoint_id = endpoint.endpoint_id.as_str();
    let user = User {
        user_id: xp_test_fixtures::primary_user_id().to_string(),
        display_name: "ss2022-native-e2e".to_string(),
        subscription_token: xp_test_fixtures::primary_token().to_string(),
        credential_epoch: 1,
        priority_tier: UserPriorityTier::default(),
        quota_reset: UserQuotaReset::default(),
    };
    let membership = NodeUserEndpointMembership {
        user_id: user.user_id.clone(),
        node_id: xp_test_fixtures::primary_node_id().to_string(),
        endpoint_id: endpoint.endpoint_id.clone(),
    };
    let users = BTreeMap::from([(user.user_id.clone(), user)]);
    let snapshot = xp::native_proxy_supervisor::build_snapshot(
        node_id,
        std::slice::from_ref(&endpoint),
        &users,
        std::slice::from_ref(&membership),
        CLUSTER_CA_KEY,
        None,
        xp::native_proxy_supervisor::VirtualLanSnapshotInput::default(),
    )
    .expect("XP builds the SS2022 snapshot");
    assert_eq!(
        snapshot
            .listeners
            .iter()
            .filter(|listener| matches!(listener, ListenerSnapshot::Ss2022 { .. }))
            .count(),
        1,
        "the native runtime publishes exactly one SS2022 listener"
    );
    assert!(
        snapshot.has_membership_identity(),
        "counters are keyed by the membership identity XP publishes"
    );

    let mut proxy = ProxyFixture::spawn_bare();
    proxy.wait_ready().await;
    timeout(
        REPLY_WAIT,
        xp::native_proxy_supervisor::publish_snapshot(proxy.socket(), snapshot),
    )
    .await
    .expect("snapshot publication timed out")
    .expect("XP publishes the snapshot over the real control socket");

    let meta: Ss2022EndpointMeta = serde_json::from_value(endpoint.meta.clone())
        .expect("fixture endpoint metadata is an SS2022 meta");
    let user_psk = credentials::derive_ss2022_user_psk_b64(CLUSTER_CA_KEY, user_id, 1)
        .expect("derive the user PSK");
    let password = ss2022_password(&meta.server_psk_b64, &user_psk);

    let (target, echo) = spawn_tcp_echo();
    let payload = b"xp-native-ss2022-attribution";
    timeout(
        REPLY_WAIT,
        reference_tcp_roundtrip(
            SocketAddr::from(([127, 0, 0, 1], port)),
            &password,
            target,
            payload,
        ),
    )
    .await
    .expect("reference TCP roundtrip timed out")
    .expect("reference TCP roundtrip");

    let mut charged = None;
    for _ in 0..100 {
        if let Ok(stats) = xp::native_proxy_supervisor::read_membership_stats(proxy.socket()).await
            && let Some(row) = stats
                .iter()
                .find(|stats| stats.user_id == user_id && stats.endpoint_id == endpoint_id)
            && row.uplink_total >= payload.len() as u64
            && row.downlink_total >= payload.len() as u64
        {
            charged = Some(row.clone());
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    let row = charged.expect("XP's own stats reader observes the membership bytes");
    assert_eq!(row.downlink_total, row.uplink_total);
    echo.abort();
}

/// Restores one environment variable when its test ends.
struct EnvGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: only this test in the binary reads this switch, and the runner used
        // for CI (`--test-threads=1`) never runs it concurrently with another test.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: see `set`.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
