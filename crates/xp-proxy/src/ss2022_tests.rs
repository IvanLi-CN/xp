use super::*;
use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::net::UdpSocket;
use xp_proxy_core::{
    CONTROL_PROTOCOL_VERSION,
    control::{ListenerSnapshot, MembershipRef, UserSnapshot},
    ss2022::{
        ClientConfig, METHOD_2022_BLAKE3_AES_128_GCM, SsAddress, connect_tcp, decode_udp_response,
        encode_udp_request,
    },
};

const SERVER_PSK: [u8; 16] = [7; 16];
const USER_PSK: [u8; 16] = [9; 16];
const OTHER_PSK: [u8; 16] = [11; 16];
const ENDPOINT: &str = "endpoint-a";

fn encoded(psk: &[u8; 16]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(psk)
}

fn user(seed: u128, user_id: &str, psk: Option<[u8; 16]>) -> UserSnapshot {
    UserSnapshot {
        uuid: uuid::Uuid::from_u128(seed).to_string(),
        user_id: user_id.into(),
        ss2022_psk_b64: psk.map(|psk| encoded(&psk)),
        hysteria2_password: None,
    }
}

fn member(user_id: &str) -> MembershipRef {
    MembershipRef {
        user_id: user_id.into(),
        endpoint_id: ENDPOINT.into(),
    }
}

fn snapshot(
    generation: u64,
    bind: std::net::SocketAddr,
    users: Vec<UserSnapshot>,
    memberships: Vec<MembershipRef>,
) -> ProxySnapshot {
    ProxySnapshot {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        generation,
        listeners: vec![ListenerSnapshot::Ss2022 {
            bind: bind.to_string(),
            endpoint_id: ENDPOINT.into(),
            method: METHOD_2022_BLAKE3_AES_128_GCM.into(),
            server_psk_b64: encoded(&SERVER_PSK),
        }],
        users,
        memberships,
        managed_tls_fallback_ready: None,
        managed_tls_fallback_reason: None,
    }
}

fn member_snapshot(generation: u64, bind: std::net::SocketAddr) -> ProxySnapshot {
    snapshot(
        generation,
        bind,
        vec![user(1, "user-a", Some(USER_PSK))],
        vec![member("user-a")],
    )
}

fn credentials() -> ClientConfig {
    ClientConfig {
        server_psk: SERVER_PSK,
        user_psk: USER_PSK,
    }
}

/// The forced-failure switch is process-wide, so every test that can run an activation
/// self-test holds this lock; no other module produces one.
static ACTIVATION_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn serial_activation() -> tokio::sync::MutexGuard<'static, ()> {
    ACTIVATION_SERIAL.lock().await
}

/// Sets the one-shot self-test failure for the guarded activation and clears it even when
/// an assertion panics before the self-test consumes it.
struct ForcedSelfTestFailure;

impl ForcedSelfTestFailure {
    fn new() -> Self {
        ss2022_listener::FORCE_SELF_TEST_FAILURE.store(true, Ordering::SeqCst);
        Self
    }
}

impl Drop for ForcedSelfTestFailure {
    fn drop(&mut self) {
        ss2022_listener::FORCE_SELF_TEST_FAILURE.store(false, Ordering::SeqCst);
    }
}

/// Delays domain resolution for UDP associations, then restores the hook on drop so a
/// panicking assertion cannot leak it into another test.
struct SlowUdpResolve;

impl SlowUdpResolve {
    fn new(millis: u64) -> Self {
        ss2022_listener::DELAY_UDP_RESOLVE_MS.store(millis, Ordering::SeqCst);
        Self
    }
}

impl Drop for SlowUdpResolve {
    fn drop(&mut self) {
        ss2022_listener::DELAY_UDP_RESOLVE_MS.store(0, Ordering::SeqCst);
    }
}

/// Reserves one port free for both TCP and UDP, then releases it for the listener.
///
/// The ephemeral TCP port a reservation starts from can already be taken by another
/// process's UDP socket, so the reservation retries with a fresh port instead of
/// failing the suite on a runner port collision.
fn reserved_port() -> u16 {
    for _ in 0..64 {
        let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        if let Ok(udp) = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)) {
            drop((tcp, udp));
            return port;
        }
    }
    panic!("no loopback port is free for both TCP and UDP");
}

fn bind(port: u16) -> std::net::SocketAddr {
    std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn replay() -> Arc<ReplayCache> {
    Arc::new(ReplayCache::new(
        REPLAY_CAPACITY,
        Duration::from_secs(REPLAY_TTL_SECS),
    ))
}

async fn spawn_echo() -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<AtomicUsize>,
) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = accepted.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (mut read, mut write) = stream.into_split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    (address, task, accepted)
}

fn totals(traffic: &traffic::TrafficContext) -> (u64, u64) {
    traffic
        .membership_stats()
        .into_iter()
        .find(|stat| stat.user_id == "user-a" && stat.endpoint_id == ENDPOINT)
        .map(|stat| (stat.uplink_total, stat.downlink_total))
        .unwrap_or((0, 0))
}

async fn wait_for_totals(traffic: &traffic::TrafficContext, expected: (u64, u64)) -> (u64, u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let current = totals(traffic);
        if current == expected || tokio::time::Instant::now() >= deadline {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn ss_listener_relays_tcp_and_charges_only_the_membership() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let port = reserved_port();
        let (echo, echo_task, accepted) = spawn_echo().await;
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager.prepare(member_snapshot(1, bind(port))).unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            1
        );
        // The activation self-test used the first member's credentials but must not
        // appear in that member's counters.
        assert_eq!(totals(&traffic), (0, 0));

        let mut session = connect_tcp(
            TcpStream::connect(bind(port)).await.unwrap(),
            &credentials(),
            &SsAddress::Ip(echo),
        )
        .await
        .unwrap();
        let payload = vec![0x5au8; 4096];
        session.write_all(&payload).await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        session.shutdown().await.unwrap();
        let expected = payload.len() as u64;
        assert_eq!(
            wait_for_totals(&traffic, (expected, expected)).await,
            (expected, expected)
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("SS2022 TCP relay must complete inside the deadline");
}

#[tokio::test]
async fn ss_handshake_is_fail_closed_without_dialing() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let port = reserved_port();
        let (echo, echo_task, accepted) = spawn_echo().await;
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        let candidate = snapshot(
            1,
            bind(port),
            vec![
                user(1, "user-a", Some(USER_PSK)),
                user(2, "user-b", Some(OTHER_PSK)),
            ],
            vec![member("user-a")],
        );
        candidate.validate().unwrap();
        manager.prepare(candidate).unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            1
        );

        let rejected = [
            // Authenticates, but is not a member of this endpoint.
            ClientConfig {
                server_psk: SERVER_PSK,
                user_psk: OTHER_PSK,
            },
            // The endpoint key is right; the user key is not authorized anywhere.
            ClientConfig {
                server_psk: SERVER_PSK,
                user_psk: [13; 16],
            },
            // The user key is right; the endpoint key is not.
            ClientConfig {
                server_psk: [8; 16],
                user_psk: USER_PSK,
            },
        ];
        for wrong in rejected {
            let mut session = connect_tcp(
                TcpStream::connect(bind(port)).await.unwrap(),
                &wrong,
                &SsAddress::Ip(echo),
            )
            .await
            .unwrap();
            session.write_all(b"probe").await.unwrap();
            let mut buffer = [0u8; 8];
            let read = timeout(Duration::from_secs(2), session.read(&mut buffer))
                .await
                .expect("rejected handshake must close promptly");
            assert!(
                matches!(read, Ok(0) | Err(_)),
                "rejected handshake must not answer: {read:?}"
            );
            assert_eq!(totals(&traffic), (0, 0));
        }
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "unauthorized sessions must never reach dialing"
        );
        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("fail-closed handshake must complete inside the deadline");
}

#[tokio::test]
async fn ss_udp_relays_and_drops_duplicate_datagrams() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let port = reserved_port();
        let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let echo_address = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            loop {
                let Ok((length, peer)) = echo.recv_from(&mut buffer).await else {
                    return;
                };
                if echo.send_to(&buffer[..length], peer).await.is_err() {
                    return;
                }
            }
        });
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager.prepare(member_snapshot(1, bind(port))).unwrap();
        activate_prepared(&manager, &runtime, &traffic)
            .await
            .unwrap();

        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let packet =
            encode_udp_request(&credentials(), &SsAddress::Ip(echo_address), b"udp-payload")
                .unwrap();
        client.send_to(&packet, bind(port)).await.unwrap();
        let mut response = vec![0u8; 4096];
        let (length, _) = timeout(Duration::from_secs(2), client.recv_from(&mut response))
            .await
            .expect("UDP relay must answer")
            .unwrap();
        let (_, payload) = decode_udp_response(&credentials(), &mut response[..length]).unwrap();
        assert_eq!(payload, b"udp-payload");

        // The identical datagram carries a replayed session identity.
        client.send_to(&packet, bind(port)).await.unwrap();
        assert!(
            timeout(Duration::from_millis(300), client.recv_from(&mut response))
                .await
                .is_err(),
            "duplicate datagram must be dropped without a response"
        );

        let expected = b"udp-payload".len() as u64;
        assert_eq!(
            wait_for_totals(&traffic, (expected, expected)).await,
            (expected, expected)
        );
        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("SS2022 UDP relay must complete inside the deadline");
}

#[tokio::test]
async fn udp_associations_expire_when_idle() {
    timeout(Duration::from_secs(10), async {
        let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let echo_address = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let mut buffer = [0u8; 256];
            loop {
                let Ok((length, peer)) = echo.recv_from(&mut buffer).await else {
                    return;
                };
                if echo.send_to(&buffer[..length], peer).await.is_err() {
                    return;
                }
            }
        });
        let listener = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let server = Arc::new(
            ss2022_listener::SsServer::build(
                ENDPOINT,
                METHOD_2022_BLAKE3_AES_128_GCM,
                &encoded(&SERVER_PSK),
                &[user(1, "user-a", Some(USER_PSK))],
                &[member("user-a")],
                replay(),
            )
            .unwrap(),
        );
        let traffic = traffic::TrafficContext::fresh();
        let mut relay = ss2022_listener::UdpRelay::new(Duration::from_millis(1_500));
        let (exits, _exited) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut packet =
            encode_udp_request(&credentials(), &SsAddress::Ip(echo_address), b"x").unwrap();
        let setup = relay
            .handle_datagram(&server, &traffic, &mut packet, client.local_addr().unwrap())
            .await
            .expect("an unknown session starts one pending association");
        let prepared = ss2022_listener::build_association(setup, &server)
            .await
            .expect("an IP target prepares immediately");
        relay.accept_outcome(
            ss2022_listener::AssociationOutcome::Ready(prepared),
            &server,
            &listener,
            &exits,
        );
        assert_eq!(relay.session_count(), 1);

        tokio::time::sleep(Duration::from_millis(1_100)).await;
        relay.sweep();
        assert_eq!(
            relay.session_count(),
            1,
            "an association inside its idle window must survive the sweep"
        );
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        relay.sweep();
        assert_eq!(
            relay.session_count(),
            0,
            "idle association must be released"
        );
        echo_task.abort();
    })
    .await
    .expect("UDP idle expiry must complete inside the deadline");
}

/// An association that fails to resolve must give its pending slot back, so a stream of
/// bad targets can never exhaust the bounded pending table.
#[tokio::test]
async fn udp_failed_association_setup_releases_its_pending_slot() {
    timeout(Duration::from_secs(10), async {
        let listener = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let server = Arc::new(
            ss2022_listener::SsServer::build(
                ENDPOINT,
                METHOD_2022_BLAKE3_AES_128_GCM,
                &encoded(&SERVER_PSK),
                &[user(1, "user-a", Some(USER_PSK))],
                &[member("user-a")],
                replay(),
            )
            .unwrap(),
        );
        let traffic = traffic::TrafficContext::fresh();
        let mut relay = ss2022_listener::UdpRelay::new(Duration::from_secs(60));
        let (exits, _exited) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut packet = encode_udp_request(
            &credentials(),
            &SsAddress::Domain("does-not-exist.invalid".into(), 53),
            b"x",
        )
        .unwrap();
        let setup = relay
            .handle_datagram(&server, &traffic, &mut packet, client.local_addr().unwrap())
            .await
            .expect("an unknown session starts one pending association");
        assert_eq!(relay.pending_count(), 1);
        let client_session_id = setup.client_session_id();
        assert!(
            ss2022_listener::build_association(setup, &server)
                .await
                .is_none()
        );
        // Mirror `prepare_association`: an unresolvable target reports `Failed`.
        relay.accept_outcome(
            ss2022_listener::AssociationOutcome::Failed { client_session_id },
            &server,
            &listener,
            &exits,
        );
        assert_eq!(relay.pending_count(), 0);
    })
    .await
    .expect("failed association setup must release its pending slot");
}

/// A slow UDP association setup must never delay TCP accepts on the same listener.
#[tokio::test]
async fn slow_udp_association_setup_does_not_delay_tcp_accept() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let port = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager.prepare(member_snapshot(1, bind(port))).unwrap();
        activate_prepared(&manager, &runtime, &traffic)
            .await
            .unwrap();

        // A domain target keeps the association setup task busy for 2.5 s.
        let slow = SlowUdpResolve::new(2_500);
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let packet = encode_udp_request(
            &credentials(),
            &SsAddress::Domain("slow.invalid".into(), 53),
            b"pending",
        )
        .unwrap();
        client.send_to(&packet, bind(port)).await.unwrap();
        // Let the listener read the datagram and start (and stall) that association.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let (echo, echo_task, _) = spawn_echo().await;
        let session = timeout(Duration::from_millis(1_000), async {
            let mut session = connect_tcp(
                TcpStream::connect(bind(port)).await.unwrap(),
                &credentials(),
                &SsAddress::Ip(echo),
            )
            .await
            .unwrap();
            session.write_all(b"accept-while-setup").await.unwrap();
            let mut echoed = [0u8; 18];
            session.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, b"accept-while-setup");
            session
        })
        .await
        .expect("TCP accept and handshake must not wait for a UDP association setup");
        drop(session);
        drop(slow);
        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("slow association setup must not stall TCP inside the deadline");
}

#[tokio::test]
async fn self_test_succeeds_and_reports_unreachable_credentials() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let tcp = listen::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let address = tcp.local_addr().unwrap();
        let udp = listen::bind_udp(address).unwrap();
        let server = Arc::new(
            ss2022_listener::SsServer::build(
                ENDPOINT,
                METHOD_2022_BLAKE3_AES_128_GCM,
                &encoded(&SERVER_PSK),
                &[user(1, "user-a", Some(USER_PSK))],
                &[member("user-a")],
                replay(),
            )
            .unwrap(),
        );
        let traffic = traffic::TrafficContext::fresh();
        traffic.sync_memberships(&[("user-a".to_string(), ENDPOINT.to_string())]);
        let traffic = Arc::new(traffic);
        let stop = Arc::new(Notify::new());
        let manager = GenerationManager::default();
        tokio::spawn(ss2022_listener::serve(
            tcp,
            udp,
            server.clone(),
            traffic.clone(),
            stop.clone(),
            manager.clone(),
        ));

        let (sink, sink_task) = ss2022_listener::start_self_test_sink().await.unwrap();
        server.self_test(address, sink, &traffic).await.unwrap();
        assert_eq!(totals(&traffic), (0, 0));

        let wrong_endpoint_key = ClientConfig {
            server_psk: [1; 16],
            user_psk: USER_PSK,
        };
        assert!(
            server
                .self_test_with(address, sink, &wrong_endpoint_key, &traffic)
                .await
                .is_err(),
            "a mismatched endpoint key must fail the self-test"
        );

        let closed = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        assert!(
            server
                .self_test_with(closed_address, sink, &credentials(), &traffic)
                .await
                .is_err(),
            "a closed port must fail the self-test"
        );
        sink_task.abort();
        stop.notify_one();
        tokio::task::yield_now().await;
    })
    .await
    .expect("self-test must complete inside the deadline");
}

#[tokio::test]
async fn ss_listener_moves_between_generations_and_releases_both_ports() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(15), async {
        let first = reserved_port();
        let second = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager.prepare(member_snapshot(1, bind(first))).unwrap();
        activate_prepared(&manager, &runtime, &traffic)
            .await
            .unwrap();

        manager.prepare(member_snapshot(2, bind(second))).unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            2
        );

        // The previous generation released both sockets before the new one bound.
        std::net::TcpListener::bind(bind(first)).unwrap();
        std::net::UdpSocket::bind(bind(first)).unwrap();
        assert!(
            TcpStream::connect(bind(first)).await.is_err(),
            "no accept task may survive the replaced generation"
        );

        std::net::TcpListener::bind(bind(second)).unwrap_err();
        let (echo, echo_task, _) = spawn_echo().await;
        let mut session = connect_tcp(
            TcpStream::connect(bind(second)).await.unwrap(),
            &credentials(),
            &SsAddress::Ip(echo),
        )
        .await
        .unwrap();
        session.write_all(b"moved").await.unwrap();
        let mut echoed = [0u8; 5];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"moved");
        session.shutdown().await.unwrap();

        assert!(runtime.stop_all().await);
        std::net::TcpListener::bind(bind(second)).unwrap();
        std::net::UdpSocket::bind(bind(second)).unwrap();
        echo_task.abort();
    })
    .await
    .expect("generation replacement must complete inside the deadline");
}

#[tokio::test]
async fn ss_partial_bind_failure_keeps_the_previous_generation() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let first = reserved_port();
        let occupied = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager.prepare(member_snapshot(1, bind(first))).unwrap();
        activate_prepared(&manager, &runtime, &traffic)
            .await
            .unwrap();

        // TCP binds, UDP cannot: the candidate must release every socket it took.
        let udp_holder = std::net::UdpSocket::bind(bind(occupied)).unwrap();
        manager.prepare(member_snapshot(2, bind(occupied))).unwrap();
        assert!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .is_err()
        );
        assert_eq!(manager.active_snapshot().unwrap().generation, 1);
        drop(udp_holder);
        std::net::TcpListener::bind(bind(occupied)).unwrap();

        let (echo, echo_task, _) = spawn_echo().await;
        let mut session = connect_tcp(
            TcpStream::connect(bind(first)).await.unwrap(),
            &credentials(),
            &SsAddress::Ip(echo),
        )
        .await
        .unwrap();
        session.write_all(b"kept").await.unwrap();
        let mut echoed = [0u8; 4];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"kept");

        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("partial bind rollback must complete inside the deadline");
}

#[tokio::test]
async fn ss_port_drops_peekable_prefixes_without_answering() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let port = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager.prepare(member_snapshot(1, bind(port))).unwrap();
        activate_prepared(&manager, &runtime, &traffic)
            .await
            .unwrap();

        let probes: [&[u8]; 4] = [
            b"\x16\x03\x01\x00\x80",
            b"PRI * HTTP/2.0\r\n\r\n",
            b"GET / HTTP/1.1\r\n\r\n",
            b"\x00\x01\x02",
        ];
        for probe in probes {
            let mut stream = TcpStream::connect(bind(port)).await.unwrap();
            let mut payload = probe.to_vec();
            // Enough bytes to finish the fixed-size SS2022 preamble and fail closed.
            payload.resize(64, 0);
            stream.write_all(&payload).await.unwrap();
            let mut buffer = [0u8; 64];
            let read = timeout(Duration::from_secs(2), stream.read(&mut buffer))
                .await
                .expect("malformed handshake must close promptly");
            assert!(
                matches!(read, Ok(0) | Err(_)),
                "SS port must answer nothing for {probe:?}: {read:?}"
            );
        }
        assert_eq!(totals(&traffic), (0, 0));

        // A random salt may begin with any of those bytes; a real client still works.
        let (echo, echo_task, _) = spawn_echo().await;
        let mut session = connect_tcp(
            TcpStream::connect(bind(port)).await.unwrap(),
            &credentials(),
            &SsAddress::Ip(echo),
        )
        .await
        .unwrap();
        session.write_all(b"after-probes").await.unwrap();
        let mut echoed = [0u8; 12];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"after-probes");

        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("SS dispatch must complete inside the deadline");
}

/// EIH wraps the user key with the endpoint key, so a member PSK never has to equal the
/// endpoint PSK. An activation self-test therefore cannot be failed by "mismatching"
/// those two values: it derives both sides from the same immutable listener credentials.
#[tokio::test]
async fn self_test_accepts_a_user_psk_unrelated_to_the_endpoint_psk() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let port = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager
            .prepare(snapshot(
                1,
                bind(port),
                vec![user(1, "user-a", Some(OTHER_PSK))],
                vec![member("user-a")],
            ))
            .unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            1
        );
        assert_eq!(manager.active_snapshot().unwrap().generation, 1);
        assert_eq!(totals(&traffic), (0, 0));
        assert!(runtime.stop_all().await);
    })
    .await
    .expect("activation with an unrelated user PSK must complete inside the deadline");
}

/// AC-5: a failing activation self-test must abort the candidate generation, keep the
/// previous one active and leave it serving real clients.
#[tokio::test]
async fn failing_self_test_aborts_activation_and_keeps_the_previous_generation() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let previous_port = reserved_port();
        let candidate_port = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());
        manager
            .prepare(member_snapshot(1, bind(previous_port)))
            .unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            1
        );

        manager
            .prepare(member_snapshot(2, bind(candidate_port)))
            .unwrap();
        let forced = ForcedSelfTestFailure::new();
        let error = activate_prepared(&manager, &runtime, &traffic)
            .await
            .expect_err("a failing self-test must abort activation");
        drop(forced);
        assert!(
            error.to_string().contains("self-test"),
            "activation must fail in the self-test branch: {error:#}"
        );
        assert_eq!(
            manager.active_snapshot().unwrap().generation,
            1,
            "the previous generation must stay active"
        );

        // The rolled-back generation still serves a real client, and the candidate
        // released both of its sockets.
        let (echo, echo_task, _) = spawn_echo().await;
        let mut session = connect_tcp(
            TcpStream::connect(bind(previous_port)).await.unwrap(),
            &credentials(),
            &SsAddress::Ip(echo),
        )
        .await
        .unwrap();
        session.write_all(b"still-serving").await.unwrap();
        let mut echoed = [0u8; 13];
        session.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"still-serving");
        session.shutdown().await.unwrap();
        std::net::TcpListener::bind(bind(candidate_port)).unwrap();
        std::net::UdpSocket::bind(bind(candidate_port)).unwrap();

        assert!(runtime.stop_all().await);
        echo_task.abort();
    })
    .await
    .expect("forced self-test failure must complete inside the deadline");
}

/// REQ-SS2022-030: a bind-only, no-members self-test must be stated in Status, and a
/// listener with a member must not claim to have skipped it.
#[tokio::test]
async fn status_reports_bind_only_ss_listener_without_members() {
    let _serial = serial_activation().await;
    timeout(Duration::from_secs(10), async {
        let empty_port = reserved_port();
        let member_port = reserved_port();
        let manager = GenerationManager::default();
        let runtime = Arc::new(ListenerRuntime::default());
        let traffic = Arc::new(traffic::TrafficContext::fresh());

        manager
            .prepare(snapshot(1, bind(empty_port), Vec::new(), Vec::new()))
            .unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            1
        );
        let response = status_response(&manager, &runtime, &traffic).await;
        assert_eq!(
            response.state,
            xp_proxy_core::control::GenerationState::Active
        );
        assert_eq!(response.self_test_skipped, vec![ENDPOINT.to_string()]);

        manager
            .prepare(member_snapshot(2, bind(member_port)))
            .unwrap();
        assert_eq!(
            activate_prepared(&manager, &runtime, &traffic)
                .await
                .unwrap(),
            2
        );
        let response = status_response(&manager, &runtime, &traffic).await;
        assert!(
            response.self_test_skipped.is_empty(),
            "a self-tested listener must not report a skip: {:?}",
            response.self_test_skipped
        );

        assert!(runtime.stop_all().await);
    })
    .await
    .expect("status self-test reporting must complete inside the deadline");
}

async fn status_response(
    manager: &GenerationManager,
    runtime: &Arc<ListenerRuntime>,
    traffic: &Arc<traffic::TrafficContext>,
) -> ControlResponse {
    let (server, mut client) = UnixStream::pair().unwrap();
    let handler = tokio::spawn(handle_control(
        server,
        manager.clone(),
        runtime.clone(),
        traffic.clone(),
    ));
    let request = ControlRequest {
        protocol_version: CONTROL_PROTOCOL_VERSION,
        request_id: "ss2022-status".into(),
        generation: 0,
        operation: ControlOperation::Status,
    };
    client
        .write_all(&encode_frame(&request).unwrap())
        .await
        .unwrap();
    let mut header = [0u8; 4];
    client.read_exact(&mut header).await.unwrap();
    let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
    client.read_exact(&mut body).await.unwrap();
    handler.abort();
    serde_json::from_slice(&body).unwrap()
}
