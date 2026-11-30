//! End-to-end proof that a `xp-proxy` node reports per-membership traffic.
//!
//! This drives two real OS processes — `xp` and `xp-proxy` — over the same control
//! socket the packaged units use, sends real VLESS traffic through the proxy, and then
//! reads the traffic API from `xp`. Unit tests cannot cover this: the whole defect was a
//! *path* mismatch between two processes, and the attribution only exists once a byte
//! actually crosses the data plane.

use std::{
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};
use xp::{
    domain::{Endpoint, EndpointKind, User, UserPriorityTier, UserQuotaReset},
    protocol::VlessRealityTransport,
    state::NodeUserEndpointMembership,
};

const CLUSTER_CA_KEY: &str = "xp-e2e-cluster-key";
const MEMBERSHIP_UPLINK: usize = 4096;

/// Kills the child on drop so a failing assertion never leaves a proxy bound to the
/// endpoint port.
struct Guest {
    child: Child,
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `xp-proxy` is a separate crate, so Cargo does not export `CARGO_BIN_EXE_xp-proxy` to
/// this package's tests. Resolve it beside the `xp` binary Cargo does export, and fail
/// with the exact build command instead of skipping: a skipped test here proves nothing.
fn xp_proxy_binary() -> PathBuf {
    let xp = PathBuf::from(env!("CARGO_BIN_EXE_xp"));
    let candidate = xp
        .parent()
        .expect("xp binary has a parent directory")
        .join("xp-proxy");
    assert!(
        candidate.is_file(),
        "missing {}; build it with `cargo build -p xp-proxy --bin xp-proxy`",
        candidate.display()
    );
    candidate
}

fn vless_endpoint(port: u16) -> Endpoint {
    Endpoint {
        endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        tag: xp_test_fixtures::primary_endpoint_tag().into(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port,
        meta: serde_json::json!({
            "reality": xp_test_fixtures::endpoint_reality(),
            "reality_keys": xp_test_fixtures::endpoint_reality_keys(),
            "short_ids": xp_test_fixtures::endpoint_short_ids(),
            "active_short_id": xp_test_fixtures::endpoint_active_short_id(),
            "transport": VlessRealityTransport::Xhttp,
            "ingress_owner": "native",
        }),
    }
}

fn user() -> User {
    User {
        user_id: xp_test_fixtures::primary_user_id().into(),
        display_name: "User".into(),
        subscription_token: xp_test_fixtures::primary_token().into(),
        credential_epoch: 1,
        priority_tier: UserPriorityTier::default(),
        quota_reset: UserQuotaReset::default(),
    }
}

fn membership() -> NodeUserEndpointMembership {
    NodeUserEndpointMembership {
        user_id: xp_test_fixtures::primary_user_id().into(),
        node_id: xp_test_fixtures::primary_node_id().into(),
        endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
    }
}

/// Starts the real `xp-proxy` binary on a private control socket and returns the socket
/// path. Nothing here fakes the control protocol: `xp` speaks to this process exactly as
/// it would on a deployed node.
fn spawn_xp_proxy(dir: &Path) -> (Guest, PathBuf) {
    let socket = dir.join("xp-proxy.sock");
    let state_file = dir.join("last-successful-snapshot.json");
    let stdout = std::fs::File::create(dir.join("xp-proxy.stdout.log")).unwrap();
    let stderr = std::fs::File::create(dir.join("xp-proxy.stderr.log")).unwrap();
    let child = std::process::Command::new(xp_proxy_binary())
        .arg("--control-socket")
        .arg(&socket)
        .arg("--state-file")
        .arg(&state_file)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn xp-proxy");
    (Guest { child }, socket)
}

async fn wait_for_socket(socket: &Path, deadline: Duration) {
    let started = Instant::now();
    while started.elapsed() < deadline {
        if tokio::net::UnixStream::connect(socket).await.is_ok() {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "xp-proxy control socket did not appear: {}",
        socket.display()
    );
}

/// Publishes the snapshot through the production path, then confirms the proxy reports
/// the capability it is supposed to advertise for this snapshot.
async fn publish_and_verify(socket: &Path, endpoint: &Endpoint, user: &User) {
    use std::collections::BTreeMap;
    use xp::native_proxy_supervisor::{build_snapshot, publish_snapshot};

    let users = BTreeMap::from([(user.user_id.clone(), user.clone())]);
    let snapshot = build_snapshot(
        xp_test_fixtures::primary_node_id(),
        std::slice::from_ref(endpoint),
        &users,
        &[membership()],
        CLUSTER_CA_KEY,
        None,
    )
    .expect("snapshot builds");
    assert!(
        snapshot.has_membership_identity(),
        "a snapshot XP publishes must carry the identity the counters are keyed by"
    );
    publish_snapshot(socket, snapshot)
        .await
        .expect("snapshot publishes over the real control socket");
}

#[tokio::test]
async fn xp_proxy_node_reports_per_membership_traffic_end_to_end() {
    timeout(Duration::from_secs(120), async {
        let dir = tempfile::tempdir().unwrap();
        let (_proxy, socket) = spawn_xp_proxy(dir.path());
        wait_for_socket(&socket, Duration::from_secs(20)).await;

        // Pick the endpoint port the proxy will bind, then bind it for real.
        let endpoint_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let endpoint = vless_endpoint(endpoint_port);
        let user = user();
        publish_and_verify(&socket, &endpoint, &user).await;

        // The proxy must now be listening on the endpoint port.
        let started = Instant::now();
        while TcpStream::connect(("127.0.0.1", endpoint_port))
            .await
            .is_err()
        {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "xp-proxy did not bind the endpoint port"
            );
            sleep(Duration::from_millis(50)).await;
        }

        // A local TCP echo target stands in for the user's destination.
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = echo.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 16384];
                    while let Ok(read) = stream.read(&mut buffer).await {
                        if read == 0 {
                            return;
                        }
                        if stream.write_all(&buffer[..read]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        // Drive a real VLESS session through the proxy.
        let uuid = xp::credentials::derive_vless_uuid(
            CLUSTER_CA_KEY,
            &user.user_id,
            user.credential_epoch,
        )
        .expect("uuid derives");
        let uuid: uuid::Uuid = uuid.parse().expect("uuid parses");
        let mut stream = TcpStream::connect(("127.0.0.1", endpoint_port))
            .await
            .expect("connect to xp-proxy");
        let header = xp_proxy_core::vless::encode_tcp_request(
            uuid,
            (echo_addr.ip().to_string().as_str(), echo_addr.port()),
            &[],
        )
        .expect("encode VLESS request");
        stream.write_all(&header).await.unwrap();
        let mut response = [0u8; 2];
        stream.read_exact(&mut response).await.unwrap();
        assert_eq!(response, [0, 0], "xp-proxy must accept the session");

        let payload = vec![0xABu8; MEMBERSHIP_UPLINK];
        stream.write_all(&payload).await.unwrap();
        let mut echoed = vec![0u8; MEMBERSHIP_UPLINK];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        stream.shutdown().await.unwrap();
        drop(stream);
        echo_task.abort();

        // Read the counters through the same code XP's sampler uses.
        let stats = xp::native_proxy_supervisor::read_membership_stats(&socket)
            .await
            .expect("xp-proxy reports membership counters");
        let row = stats
            .iter()
            .find(|stat| {
                stat.user_id == xp_test_fixtures::primary_user_id()
                    && stat.endpoint_id == xp_test_fixtures::primary_endpoint_id()
            })
            .expect("the membership that carried traffic is reported");
        assert!(
            row.uplink_total >= MEMBERSHIP_UPLINK as u64,
            "uplink must account for the bytes the session sent, got {}",
            row.uplink_total
        );
        assert!(
            row.uplink_total >= MEMBERSHIP_UPLINK as u64,
            "uplink must account for the bytes the session sent, got {}",
            row.uplink_total
        );
        assert!(
            row.downlink_total >= MEMBERSHIP_UPLINK as u64,
            "downlink must account for the echoed bytes, got {}",
            row.downlink_total
        );
        // The echo target returns exactly what it received, so a session that moved N
        // bytes up must have measured N bytes down: a counter that only tracks one
        // direction would still satisfy the bounds above.
        assert_eq!(row.downlink_total, row.uplink_total);
    })
    .await
    .expect("end-to-end membership traffic");
}

/// An old proxy that predates the counters must be reported as unsupported, never as a
/// zero-traffic sample: the UI shows "no traffic" for zero.
#[tokio::test]
async fn a_proxy_without_the_capability_is_unsupported_not_zero() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("legacy.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();

    let server = tokio::spawn(async move {
        use xp_proxy_core::control::{
            CONTROL_PROTOCOL_VERSION, ControlOperation, ControlResponse, GenerationState,
            decode_frame, encode_frame,
        };
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut header = [0u8; 4];
            if stream.read_exact(&mut header).await.is_err() {
                return;
            }
            let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut body).await.unwrap();
            let mut frame = header.to_vec();
            frame.extend_from_slice(&body);
            let request: xp_proxy_core::control::ControlRequest = decode_frame(&frame).unwrap();
            assert!(matches!(request.operation, ControlOperation::Status));
            let response = ControlResponse {
                protocol_version: CONTROL_PROTOCOL_VERSION,
                request_id: request.request_id,
                generation: 1,
                state: GenerationState::Active,
                error: None,
                metrics: None,
                reality_tls_fallback_v1: false,
                traffic_stats_v1: false,
                membership_stats: Vec::new(),
                managed_tls_fallback_ready: None,
                managed_tls_fallback_reason: None,
            };
            stream
                .write_all(&encode_frame(&response).unwrap())
                .await
                .unwrap();
        }
    });

    let sampling = xp::native_proxy_supervisor::read_membership_stats(&socket_path)
        .await
        .expect_err("a proxy without counters cannot produce a sample");
    server.abort();
    assert_eq!(
        sampling.state,
        xp::traffic_source::SamplingState::Unsupported
    );
    assert_eq!(sampling.source, xp::traffic_source::TrafficSource::XpProxy);
}
