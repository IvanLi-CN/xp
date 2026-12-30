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

use chrono::{DateTime, Utc};
use clap::Parser;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, sleep, timeout},
};
use xp::{
    config::Cli,
    domain::{Endpoint, EndpointKind, User, UserPriorityTier, UserQuotaReset},
    node_history::{NodeHistoryHandle, NodeTrafficSample, TrafficSample, TrafficWindow},
    node_runtime::{LocalNodeRuntimeSnapshot, NodeRuntimeSummary, RuntimeSummaryStatus},
    protocol::VlessRealityTransport,
    state::NodeUserEndpointMembership,
    traffic_source::{LocalMembership, collect},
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

/// Serializes process-environment mutation with every test in this binary that can read
/// it (`tempfile` reads `TMPDIR`). Rust tests run concurrently, and `set_var` is unsafe
/// precisely because a concurrent `getenv` may observe a reallocated `environ`.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Restores the environment when its test ends, so later tests never inherit a runtime
/// file or socket that no longer exists.
struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, previous) in &self.0 {
            // SAFETY: every test that reads or writes the environment holds ENV_LOCK.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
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

fn runtime() -> LocalNodeRuntimeSnapshot {
    LocalNodeRuntimeSnapshot {
        node_id: xp_test_fixtures::primary_node_id().to_owned(),
        summary: NodeRuntimeSummary {
            status: RuntimeSummaryStatus::Up,
            updated_at: xp_test_fixtures::timestamp_at20260520_t000000_z().to_owned(),
        },
        components: Vec::new(),
        ingress_runtime: None,
        recent_slots: Vec::new(),
        events: Vec::new(),
    }
}

async fn record_sample(
    handle: &NodeHistoryHandle,
    now: DateTime<Utc>,
    sample: xp::traffic_source::TrafficSample,
) {
    let complete = sample.is_complete();
    let node_sample = NodeTrafficSample {
        totals: sample
            .totals
            .into_iter()
            .map(|totals| xp::node_history::NodeTrafficTotals {
                membership_key: totals.membership_key,
                user_id: totals.user_id,
                is_probe: totals.is_probe,
                uplink_total: totals.uplink_total,
                downlink_total: totals.downlink_total,
                scope_excluded: totals.scope_excluded,
            })
            .collect(),
        unavailable_users: sample.unavailable_users,
        complete,
        warnings: sample.warnings,
        cycle: None,
        user_cycles: std::collections::BTreeMap::new(),
    };
    handle
        .record_traffic_sample_with_status(
            now,
            xp_test_fixtures::primary_node_id(),
            TrafficSample::collected(sample.sampling, node_sample),
            runtime(),
        )
        .await;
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
    use xp::native_proxy_supervisor::{VirtualLanSnapshotInput, build_snapshot, publish_snapshot};

    let users = BTreeMap::from([(user.user_id.clone(), user.clone())]);
    let snapshot = build_snapshot(
        xp_test_fixtures::primary_node_id(),
        std::slice::from_ref(endpoint),
        &users,
        &[membership()],
        CLUSTER_CA_KEY,
        None,
        VirtualLanSnapshotInput::default(),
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

        // Point the production sampler at this real proxy. The first sample only
        // establishes baselines; the live traffic then produces a known delta.
        let _env_lock = ENV_LOCK.lock().await;
        let _restore = EnvRestore(vec![
            (
                "XP_RUNTIME_STATE_FILE",
                std::env::var_os("XP_RUNTIME_STATE_FILE"),
            ),
            (
                "XP_NATIVE_PROXY_CONTROL_SOCKET",
                std::env::var_os("XP_NATIVE_PROXY_CONTROL_SOCKET"),
            ),
        ]);
        let runtime_file = dir.path().join("runtime.json");
        std::fs::write(&runtime_file, r#"{"runtime":"xp-proxy","state":"active"}"#).unwrap();
        // SAFETY: ENV_LOCK is held for this whole test, including the reads below.
        unsafe {
            std::env::set_var("XP_RUNTIME_STATE_FILE", &runtime_file);
            std::env::set_var("XP_NATIVE_PROXY_CONTROL_SOCKET", &socket);
        }
        let config = Cli::try_parse_from([
            "xp",
            "--xray-api-addr",
            "127.0.0.1:1",
            "--data-dir",
            dir.path().to_str().unwrap(),
        ])
        .unwrap()
        .config;
        let history = NodeHistoryHandle::from_config(&config);
        let memberships = vec![
            LocalMembership::new(
                xp_test_fixtures::primary_user_id(),
                xp_test_fixtures::primary_endpoint_id(),
            ),
            // Same user on an endpoint this proxy does not serve: the user series must
            // stay a counted lower bound rather than disappear.
            LocalMembership::new(
                xp_test_fixtures::primary_user_id(),
                xp_test_fixtures::secondary_endpoint_id(),
            ),
            LocalMembership::new(
                xp_test_fixtures::secondary_user_id(),
                xp_test_fixtures::secondary_endpoint_id(),
            ),
        ];
        let first_sample_at = "2026-05-20T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let second_sample_at = "2026-05-20T00:05:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut first = None;
        for _ in 0..100 {
            let sample = collect(&config, &memberships)
                .await
                .expect("first sample from the real proxy");
            let served = sample.totals.iter().any(|totals| {
                totals.user_id.as_deref() == Some(xp_test_fixtures::primary_user_id())
                    && totals.membership_key
                        == format!(
                            "{}::{}",
                            xp_test_fixtures::primary_user_id(),
                            xp_test_fixtures::primary_endpoint_id()
                        )
                    && !totals.scope_excluded
            });
            if served {
                first = Some(sample);
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let first = first.expect(
            "a served membership with zero counters is inside the Traffic Scope after activation",
        );
        record_sample(&history, first_sample_at, first).await;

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

        // Counter updates happen after the relay copies finish, so the close can race
        // the sampler. Poll the same control path XP uses instead of sleeping.
        let mut row = None;
        let mut last_error = None;
        for _ in 0..100 {
            match xp::native_proxy_supervisor::read_membership_stats(&socket).await {
                Ok(stats) => {
                    assert!(
                        stats.iter().all(|stat| {
                            stat.endpoint_id != xp_test_fixtures::secondary_endpoint_id()
                        }),
                        "the proxy only reports memberships inside its Traffic Scope"
                    );
                    let candidate = stats.into_iter().find(|stat| {
                        stat.user_id == xp_test_fixtures::primary_user_id()
                            && stat.endpoint_id == xp_test_fixtures::primary_endpoint_id()
                    });
                    if let Some(candidate) = candidate
                        && candidate.uplink_total >= MEMBERSHIP_UPLINK as u64
                        && candidate.downlink_total >= MEMBERSHIP_UPLINK as u64
                    {
                        row = Some(candidate);
                        break;
                    }
                }
                Err(error) => last_error = Some(error),
            }
            sleep(Duration::from_millis(10)).await;
        }
        let row = row.unwrap_or_else(|| {
            panic!("counters reflect the completed session; last error: {last_error:?}")
        });
        // The echo target returns exactly what it received, so a session that moved N
        // bytes up must have measured N bytes down: a counter that only tracks one
        // direction would still satisfy the bounds above.
        assert_eq!(row.downlink_total, row.uplink_total);

        let sample = collect(&config, &memberships)
            .await
            .expect("second sample from the real proxy");
        let ss_membership = sample
            .totals
            .iter()
            .find(|totals| totals.user_id.as_deref() == Some(xp_test_fixtures::secondary_user_id()))
            .expect("the SS2022 membership stays visible");
        assert!(ss_membership.scope_excluded);
        assert_eq!(ss_membership.uplink_total, 0);
        assert!(!sample.is_complete());
        assert!(
            sample
                .warnings
                .iter()
                .any(|warning| warning.contains(xp_test_fixtures::secondary_endpoint_id())),
            "the scope gap names the uncounted endpoint"
        );
        record_sample(&history, second_sample_at, sample).await;

        let report = history
            .node_traffic_report(
                xp_test_fixtures::primary_node_id(),
                TrafficWindow::Hours24,
                second_sample_at,
            )
            .await
            .unwrap();
        let bucket = report
            .current
            .iter()
            .find(|point| point.start_at == "2026-05-20T00:00:00Z")
            .unwrap();
        assert!(
            bucket
                .uplink_bytes
                .is_some_and(|bytes| bytes >= MEMBERSHIP_UPLINK as u64),
            "the node keeps the counted bytes as a lower bound"
        );
        assert!(!bucket.complete);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains(xp_test_fixtures::secondary_endpoint_id()))
        );

        let user_report = history
            .user_traffic_report(
                xp_test_fixtures::primary_user_id(),
                Some(xp_test_fixtures::primary_node_id()),
                TrafficWindow::Hours24,
                second_sample_at,
            )
            .await
            .unwrap();
        let user_bucket = user_report
            .current
            .iter()
            .find(|point| point.start_at == "2026-05-20T00:00:00Z")
            .unwrap();
        assert!(
            user_bucket
                .uplink_bytes
                .is_some_and(|bytes| bytes >= MEMBERSHIP_UPLINK as u64)
        );
        // This user also owns an uncounted membership, so the series is a lower bound.
        assert!(!user_bucket.complete);

        let ss_report = history
            .user_traffic_report(
                xp_test_fixtures::secondary_user_id(),
                Some(xp_test_fixtures::primary_node_id()),
                TrafficWindow::Hours24,
                second_sample_at,
            )
            .await
            .unwrap();
        let ss_bucket = ss_report
            .current
            .iter()
            .find(|point| point.start_at == "2026-05-20T00:00:00Z")
            .unwrap();
        assert_eq!(ss_bucket.total_bytes, Some(0));
        assert!(!ss_bucket.complete);
        assert!(
            ss_report
                .warnings
                .iter()
                .any(|warning| warning.contains("traffic scope excludes"))
        );
    })
    .await
    .expect("end-to-end membership traffic");
}

/// An old proxy that predates the counters must be reported as unsupported, never as a
/// zero-traffic sample: the UI shows "no traffic" for zero.
#[tokio::test]
async fn a_proxy_without_the_capability_is_unsupported_not_zero() {
    let _env_lock = ENV_LOCK.lock().await;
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
                self_test_skipped: Vec::new(),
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
