//! Quota sampling and bans on the native data plane.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, oneshot};

use super::super::run_quota_tick_at_with_source;
use super::test_store_init;
use crate::{
    config::Config,
    domain::{EndpointKind, Node, NodeQuotaReset},
    ip_geo_db::SharedGeoResolver,
    reconcile::ReconcileHandle,
    state::{DesiredStateCommand, JsonSnapshotStore, membership_key},
    traffic_source::{TrafficSource, TrafficSourceSelection},
};

fn test_time(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&Utc)
}

async fn read_control_request(
    stream: &mut tokio::net::UnixStream,
) -> Option<xp_proxy_core::control::ControlRequest> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await.ok()?;
    let length = u32::from_be_bytes(header) as usize;
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await.ok()?;
    let mut frame = header.to_vec();
    frame.extend_from_slice(&body);
    xp_proxy_core::control::decode_frame(&frame).ok()
}

async fn write_control_response(
    stream: &mut tokio::net::UnixStream,
    response: &xp_proxy_core::control::ControlResponse,
) -> std::io::Result<()> {
    let frame = xp_proxy_core::control::encode_frame(response).map_err(std::io::Error::other)?;
    stream.write_all(&frame).await
}

/// Serves the two control requests `read_membership_stats` issues and publishes
/// the current membership counters from `stats` on every TrafficStats request.
async fn start_native_control_socket(
    dir: &std::path::Path,
    stats: Arc<Mutex<Vec<xp_proxy_core::MembershipTrafficStats>>>,
) -> (std::path::PathBuf, oneshot::Sender<()>) {
    use xp_proxy_core::control::{
        CONTROL_PROTOCOL_VERSION, ControlOperation, ControlResponse, GenerationState,
    };

    let socket = dir.join("xp-proxy.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let stats = stats.clone();
                    tokio::spawn(async move {
                        while let Some(request) = read_control_request(&mut stream).await {
                            let membership_stats = match request.operation {
                                ControlOperation::TrafficStats => stats.lock().await.clone(),
                                _ => Vec::new(),
                            };
                            let response = ControlResponse {
                                protocol_version: CONTROL_PROTOCOL_VERSION,
                                request_id: request.request_id.clone(),
                                generation: 1,
                                state: GenerationState::Active,
                                error: None,
                                metrics: None,
                                reality_tls_fallback_v1: false,
                                traffic_stats_v1: true,
                                membership_stats,
                                managed_tls_fallback_ready: None,
                                managed_tls_fallback_reason: None,
                            };
                            if write_control_response(&mut stream, &response).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        }
    });
    (socket, shutdown_tx)
}

struct NativeQuotaFixture {
    tmp: tempfile::TempDir,
    config: Config,
    store: Arc<Mutex<JsonSnapshotStore>>,
    node_id: String,
    membership: String,
    unserved_membership: String,
    user_id: String,
    endpoint_id: String,
}

async fn native_quota_fixture(limit_bytes: u64) -> NativeQuotaFixture {
    let tmp = tempfile::tempdir().unwrap();
    let (config, store) = test_store_init(tmp.path(), "127.0.0.1:1".parse().unwrap(), true);
    let (node_id, user_id, endpoint_id, unserved_membership): (String, String, String, String) = {
        let mut store = store.lock().await;
        let node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
                access_host: xp_test_fixtures::label_empty().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
                quota_limit_bytes: limit_bytes,
                quota_reset: NodeQuotaReset::Monthly {
                    day_of_month: 1,
                    tz_offset_minutes: Some(0),
                },
            })
            .unwrap();
        let user = store.create_user("alice".to_string(), None).unwrap();
        store
            .state_mut()
            .users
            .get_mut(&user.user_id)
            .unwrap()
            .priority_tier = crate::domain::UserPriorityTier::P2;
        let endpoint = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::VlessRealityVisionTcp,
                443,
                serde_json::json!({"reality": xp_test_fixtures::endpoint_reality()}),
            )
            .unwrap();
        // SS2022 is not served by the native data plane; it must still share the
        // user's node quota and receive the same ban.
        let unserved = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                serde_json::json!({}),
            )
            .unwrap();
        DesiredStateCommand::ReplaceUserAccess {
            user_id: user.user_id.clone(),
            endpoint_ids: vec![endpoint.endpoint_id.clone(), unserved.endpoint_id.clone()],
        }
        .apply(store.state_mut())
        .unwrap();
        store.save().unwrap();
        (
            node_id,
            user.user_id.clone(),
            endpoint.endpoint_id,
            membership_key(&user.user_id, &unserved.endpoint_id),
        )
    };
    let membership = membership_key(&user_id, &endpoint_id);
    NativeQuotaFixture {
        tmp,
        config,
        store,
        node_id,
        membership,
        unserved_membership,
        user_id,
        endpoint_id,
    }
}

fn native_selection(
    fixture: &NativeQuotaFixture,
    control_socket: std::path::PathBuf,
) -> TrafficSourceSelection {
    TrafficSourceSelection {
        source: TrafficSource::XpProxy,
        xray_api_addr: fixture.config.xray_api_addr,
        control_socket,
    }
}

#[tokio::test]
async fn native_runtime_samples_usage_and_bans_from_the_control_socket() {
    let fixture = native_quota_fixture(1024 * 1024 * 1024).await;
    let stats = Arc::new(Mutex::new(vec![xp_proxy_core::MembershipTrafficStats {
        user_id: fixture.user_id.clone(),
        endpoint_id: fixture.endpoint_id.clone(),
        uplink_total: 1_000,
        downlink_total: 500,
    }]));
    let (socket, shutdown) = start_native_control_socket(fixture.tmp.path(), stats.clone()).await;
    let selection = native_selection(&fixture, socket);
    let geo = SharedGeoResolver::new(&fixture.config);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let reconcile = ReconcileHandle::from_sender(tx);

    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &selection,
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        let usage = store.get_membership_usage(&fixture.membership).unwrap();
        assert_eq!(usage.used_bytes, 1_500);
        assert!(!usage.quota_banned);
    }

    // Only the delta between samples is charged.
    {
        let mut stats = stats.lock().await;
        stats[0].uplink_total = 3_000;
        stats[0].downlink_total = 700;
    }
    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:01:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &selection,
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        let usage = store.get_membership_usage(&fixture.membership).unwrap();
        assert_eq!(usage.used_bytes, 1_500 + 2_000 + 200);
        assert!(!usage.quota_banned);
    }

    // Exhaust the bank: the ban must be written locally and trigger reconcile.
    stats.lock().await[0].uplink_total = 2 * 1024 * 1024 * 1024;
    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:02:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &selection,
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        let usage = store.get_membership_usage(&fixture.membership).unwrap();
        assert!(usage.quota_banned);
        // The unserved SS2022 membership shares the ban but never receives a
        // fabricated native counter.
        let unserved = store
            .get_membership_usage(&fixture.unserved_membership)
            .unwrap();
        assert!(unserved.quota_banned);
        assert_eq!(unserved.used_bytes, 0);
    }
    assert!(
        rx.try_recv().is_ok(),
        "a quota ban must request a full reconcile"
    );

    let _ = shutdown.send(());
}

#[tokio::test]
async fn unavailable_native_source_does_not_advance_usage_or_ip_minute() {
    let fixture = native_quota_fixture(1024 * 1024 * 1024).await;
    let stats = Arc::new(Mutex::new(vec![xp_proxy_core::MembershipTrafficStats {
        user_id: fixture.user_id.clone(),
        endpoint_id: fixture.endpoint_id.clone(),
        uplink_total: 1_000,
        downlink_total: 0,
    }]));
    let (socket, shutdown) = start_native_control_socket(fixture.tmp.path(), stats.clone()).await;
    let geo = SharedGeoResolver::new(&fixture.config);
    let reconcile = ReconcileHandle::noop();

    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, socket),
    )
    .await
    .unwrap();
    let seen_at = {
        let store = fixture.store.lock().await;
        let usage = store.get_membership_usage(&fixture.membership).unwrap();
        assert_eq!(usage.used_bytes, 1_000);
        usage.last_seen_at
    };

    // A missing control socket is an unavailable source, not a zero sample.
    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:01:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, fixture.tmp.path().join("missing.sock")),
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        let usage = store.get_membership_usage(&fixture.membership).unwrap();
        assert_eq!(usage.used_bytes, 1_000);
        assert_eq!(usage.last_seen_at, seen_at);
        assert_eq!(store.latest_inbound_ip_usage_minute(), None);
        assert!(store.inbound_ip_usage().online_stats_unavailable);
    }

    let _ = shutdown.send(());
}

#[tokio::test]
async fn native_node_without_a_served_membership_still_marks_online_stats_unavailable() {
    let fixture = native_quota_fixture(1024 * 1024 * 1024).await;
    let native_endpoint_id = {
        let store = fixture.store.lock().await;
        store
            .state()
            .endpoints
            .values()
            .find(|endpoint| {
                endpoint.node_id == fixture.node_id
                    && endpoint.kind == EndpointKind::VlessRealityVisionTcp
            })
            .map(|endpoint| endpoint.endpoint_id.clone())
            .expect("native fixture has a VLESS endpoint")
    };
    {
        let mut store = fixture.store.lock().await;
        store.delete_endpoint(&native_endpoint_id).unwrap();
    }
    let geo = SharedGeoResolver::new(&fixture.config);
    let reconcile = ReconcileHandle::noop();

    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, fixture.tmp.path().join("missing.sock")),
    )
    .await
    .unwrap();

    let store = fixture.store.lock().await;
    assert!(store.inbound_ip_usage().online_stats_unavailable);
    assert_eq!(store.latest_inbound_ip_usage_minute(), None);
}

#[tokio::test]
async fn cycle_rollover_unbans_without_a_readable_counter_source() {
    let fixture = native_quota_fixture(1024 * 1024 * 1024).await;
    let stats = Arc::new(Mutex::new(vec![xp_proxy_core::MembershipTrafficStats {
        user_id: fixture.user_id.clone(),
        endpoint_id: fixture.endpoint_id.clone(),
        uplink_total: 0,
        downlink_total: 0,
    }]));
    let (socket, shutdown) = start_native_control_socket(fixture.tmp.path(), stats).await;
    let geo = SharedGeoResolver::new(&fixture.config);
    let reconcile = ReconcileHandle::noop();

    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, socket),
    )
    .await
    .unwrap();
    {
        let mut store = fixture.store.lock().await;
        store
            .set_quota_banned(&fixture.membership, "2026-02-10T00:00:00Z".to_string())
            .unwrap();
    }

    // The next cycle starts while the source is unreadable; the ban must still expire.
    run_quota_tick_at_with_source(
        test_time("2026-03-01T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, fixture.tmp.path().join("missing.sock")),
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        let usage = store.get_membership_usage(&fixture.membership).unwrap();
        assert!(!usage.quota_banned);
        assert_eq!(usage.quota_banned_at, None);
    }

    let _ = shutdown.send(());
}

#[tokio::test]
async fn cycle_rollover_does_not_charge_previous_cycle_usage_of_an_unserved_membership() {
    let fixture = native_quota_fixture(1024 * 1024 * 1024).await;
    let stats = Arc::new(Mutex::new(vec![xp_proxy_core::MembershipTrafficStats {
        user_id: fixture.user_id.clone(),
        endpoint_id: fixture.endpoint_id.clone(),
        uplink_total: 0,
        downlink_total: 0,
    }]));
    let (socket, shutdown) = start_native_control_socket(fixture.tmp.path(), stats).await;
    let geo = SharedGeoResolver::new(&fixture.config);
    let reconcile = ReconcileHandle::noop();

    // The SS2022 membership is not served by the native plane, so its usage can
    // only come from the previous cycle's durable state.
    {
        let mut store = fixture.store.lock().await;
        store
            .set_quota_banned(
                &fixture.unserved_membership,
                "2026-02-10T00:00:00Z".to_string(),
            )
            .unwrap();
        store
            .update_usage(|usage| {
                usage
                    .memberships
                    .get_mut(&fixture.unserved_membership)
                    .unwrap()
                    .used_bytes = 512 * 1024 * 1024;
            })
            .unwrap();
    }

    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, socket),
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        assert!(
            store
                .get_membership_usage(&fixture.unserved_membership)
                .unwrap()
                .quota_banned
        );
    }

    // New cycle: the unserved membership still has no counter, and its old
    // usage must not be charged against the fresh bank.
    run_quota_tick_at_with_source(
        test_time("2026-03-01T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, fixture.tmp.path().join("missing.sock")),
    )
    .await
    .unwrap();
    {
        let store = fixture.store.lock().await;
        let usage = store
            .get_membership_usage(&fixture.unserved_membership)
            .unwrap();
        assert_eq!(usage.used_bytes, 0);
        assert!(!usage.quota_banned);
    }

    let _ = shutdown.send(());
}

#[tokio::test]
async fn a_user_with_two_served_memberships_is_charged_once_per_tick() {
    let fixture = native_quota_fixture(1024 * 1024 * 1024).await;
    let second_endpoint_id = {
        let mut store = fixture.store.lock().await;
        let endpoint = store
            .create_endpoint(
                fixture.node_id.clone(),
                EndpointKind::VlessRealityVisionTcp,
                8443,
                serde_json::json!({"reality": xp_test_fixtures::endpoint_reality()}),
            )
            .unwrap();
        DesiredStateCommand::ReplaceUserAccess {
            user_id: fixture.user_id.clone(),
            endpoint_ids: vec![fixture.endpoint_id.clone(), endpoint.endpoint_id.clone()],
        }
        .apply(store.state_mut())
        .unwrap();
        store.save().unwrap();
        endpoint.endpoint_id
    };
    let stats = Arc::new(Mutex::new(vec![
        xp_proxy_core::MembershipTrafficStats {
            user_id: fixture.user_id.clone(),
            endpoint_id: fixture.endpoint_id.clone(),
            uplink_total: 300,
            downlink_total: 0,
        },
        xp_proxy_core::MembershipTrafficStats {
            user_id: fixture.user_id.clone(),
            endpoint_id: second_endpoint_id.clone(),
            uplink_total: 200,
            downlink_total: 0,
        },
    ]));
    let (socket, shutdown) = start_native_control_socket(fixture.tmp.path(), stats).await;
    let geo = SharedGeoResolver::new(&fixture.config);
    let reconcile = ReconcileHandle::noop();

    run_quota_tick_at_with_source(
        test_time("2026-02-10T00:00:00Z"),
        &fixture.config,
        &fixture.store,
        &reconcile,
        &geo,
        &native_selection(&fixture, socket),
    )
    .await
    .unwrap();

    let (pacing, first, second) = {
        let store = fixture.store.lock().await;
        (
            store
                .get_user_node_pacing(&fixture.user_id, &fixture.node_id)
                .unwrap(),
            store.get_membership_usage(&fixture.membership).unwrap(),
            store
                .get_membership_usage(&membership_key(&fixture.user_id, &second_endpoint_id))
                .unwrap(),
        )
    };
    assert_eq!(first.used_bytes, 300);
    assert_eq!(second.used_bytes, 200);
    assert_eq!(pacing.last_total_used_bytes, 500);

    let _ = shutdown.send(());
}
