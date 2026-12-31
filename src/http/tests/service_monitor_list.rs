use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::json;
use tower::util::ServiceExt;

use super::*;
use crate::{
    uptime_monitor::{Observation, ObservationError, ObservationOutcome},
    uptime_runtime::UptimeHandle,
};

fn status_observation(
    monitor_id: &str,
    observer_node_id: &str,
    observer_set_node_ids: &[String],
    slot: u64,
    observed_at: u64,
    outcome: ObservationOutcome,
) -> Observation {
    Observation {
        monitor_id: monitor_id.to_owned(),
        revision: 1,
        observer_node_id: observer_node_id.to_owned(),
        observer_set_node_ids: observer_set_node_ids.to_vec(),
        expected_observer_count: u32::try_from(observer_set_node_ids.len()).unwrap(),
        slot_unix_seconds: slot,
        observed_at_unix_seconds: observed_at,
        outcome,
        error: (outcome == ObservationOutcome::Failure).then_some(ObservationError::TcpConnect),
        latency_ms: xp_test_fixtures::none(),
        status_code: None,
        packet_loss_percent: 0,
        ad_hoc: false,
    }
}

async fn list_monitor(app: &axum::Router, monitor_id: &str) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/monitors"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["monitor_id"] == monitor_id)
        .cloned()
        .expect("created monitor in list")
}

async fn detail_status(app: &axum::Router, monitor_id: &str) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/monitors/{monitor_id}/status"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await
}

fn assert_list_matches_detail(item: &serde_json::Value, detail: &serde_json::Value) {
    assert_eq!(item["status"], detail["status"]);
    assert_eq!(item["quality"], detail["quality"]);
    assert_eq!(item["stale"], detail["stale"]);
}

#[tokio::test]
async fn monitor_list_shares_status_with_detail_and_reports_incomplete_slot_as_unknown() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, _store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());

    let local_node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
    let observer_set = vec![
        local_node_id.clone(),
        xp_test_fixtures::identifier_ulid_a().to_owned(),
        xp_test_fixtures::identifier_ulid_b().to_owned(),
        xp_test_fixtures::identifier_ulid_c().to_owned(),
        xp_test_fixtures::identifier_ulid_e().to_owned(),
    ];
    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Example",
                "target": {
                    "kind": "https",
                    "url": format!("{}/health", xp_test_fixtures::primary_api_url()),
                },
                "interval_seconds": 60,
                "observer_policy": {
                    "mode": "include",
                    "node_ids": observer_set.clone(),
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let monitor = body_json(created).await;
    let monitor_id = monitor["monitor_id"].as_str().unwrap().to_owned();

    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let slot = now / 60 * 60;
    let uptime = UptimeHandle::load(&config.data_dir).unwrap();

    // Only the local observer reported for the slot: the list must not turn one node-local
    // failure into the cluster status, and it must match the per-monitor status endpoint.
    uptime
        .record(status_observation(
            &monitor_id,
            &local_node_id,
            &observer_set,
            slot,
            now,
            ObservationOutcome::Failure,
        ))
        .await
        .unwrap();
    let item = list_monitor(&app, &monitor_id).await;
    let detail = detail_status(&app, &monitor_id).await;
    assert_eq!(item["status"], "unknown");
    assert_eq!(item["quality"], "local_only");
    assert_eq!(item["stale"], false);
    assert_list_matches_detail(&item, &detail);

    // Once every observer has a result for the same slot the aggregate status becomes degraded.
    for observer_node_id in &observer_set[1..] {
        uptime
            .record(status_observation(
                &monitor_id,
                observer_node_id,
                &observer_set,
                slot,
                now,
                ObservationOutcome::Success,
            ))
            .await
            .unwrap();
    }
    let item = list_monitor(&app, &monitor_id).await;
    let detail = detail_status(&app, &monitor_id).await;
    assert_eq!(item["status"], "degraded");
    assert_eq!(item["quality"], "local_only");
    assert_eq!(item["stale"], false);
    assert_list_matches_detail(&item, &detail);
}

#[tokio::test]
async fn monitor_history_watermark_uses_latest_scheduled_across_local_and_repository() {
    use crate::{
        history_sync::{CanonicalSegment, Cursor, SyncRecord},
        state::history_repository::{
            HistoryStorage,
            control::{RepositoryCapacity, RepositoryMember, RepositoryMembership},
            identity::{
                Ed25519PublicKey, RepositoryNodeId, RepositoryNodeIdentity, X25519PublicKey,
            },
            replica::RepositoryReplicaRuntime,
        },
        uptime_monitor::{
            ExpectedSlotRange, MonitorLifecycle, ObserverPolicy, ObserverPolicyMode,
            ServiceMonitor, UPTIME_HISTORY_SCHEMA, UPTIME_HISTORY_STREAM, UptimeHistoryPayload,
        },
    };
    use ed25519_dalek::SigningKey;

    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let local_node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
    let observer_a = xp_test_fixtures::identifier_ulid_a().to_owned();
    let observer_b = xp_test_fixtures::identifier_ulid_b().to_owned();
    let monitor_id = xp_test_fixtures::identifier_ulid_e().to_owned();
    let observer_set = vec![observer_a.clone(), observer_b.clone()];
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let t_repo = (now / 60 * 60).saturating_sub(600);

    // Seed the local history repository with one scheduled observation at t_repo and a newer gap.
    let key = SigningKey::from_bytes(&[17; 32]);
    let source_identity = RepositoryNodeIdentity::new(
        RepositoryNodeId::try_from(observer_a.clone()).unwrap(),
        Ed25519PublicKey::from_bytes(key.verifying_key().to_bytes()).unwrap(),
        X25519PublicKey::from_bytes([18; 32]).unwrap(),
    )
    .unwrap();
    let repo_obs = status_observation(
        &monitor_id,
        &observer_a,
        &observer_set,
        t_repo,
        t_repo,
        ObservationOutcome::Success,
    );
    let repo_obs_payload =
        serde_json::to_vec(&UptimeHistoryPayload::from_observation(&repo_obs)).unwrap();
    let gap_payload = serde_json::to_vec(&UptimeHistoryPayload::from_capture_gap(
        monitor_id.clone(),
        1,
        observer_a.clone(),
        ExpectedSlotRange {
            start_slot_unix_seconds: t_repo + 60,
            end_slot_unix_seconds: t_repo + 60,
            interval_seconds: 60,
            observer_set_node_ids: observer_set.clone(),
        },
    ))
    .unwrap();
    let segment = CanonicalSegment::new(
        "cluster-test",
        Cursor::new(&observer_a, 1, UPTIME_HISTORY_STREAM, 0).unwrap(),
        vec![
            SyncRecord::new(
                &monitor_id,
                &observer_a,
                UPTIME_HISTORY_SCHEMA,
                1,
                format!("obs-{t_repo}").into_bytes(),
                repo_obs_payload,
                false,
            ),
            SyncRecord::new(
                &monitor_id,
                &observer_a,
                UPTIME_HISTORY_SCHEMA,
                1,
                format!("gap-{}", t_repo + 60).into_bytes(),
                gap_payload,
                false,
            ),
        ],
        None,
        t_repo,
        t_repo + 60,
    )
    .unwrap()
    .sign(&key)
    .unwrap();
    {
        let storage = HistoryStorage::open(&config.data_dir);
        storage.build_repository_subject_indexes().unwrap();
        let mut runtime = RepositoryReplicaRuntime::load(storage).unwrap();
        runtime
            .receive_wire(
                "cluster-test",
                &source_identity,
                &segment.wire_bytes().unwrap(),
                t_repo + 60,
            )
            .unwrap();
    }

    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    {
        let mut store = store.lock().await;
        store.state_mut().service_monitors.insert(
            monitor_id.clone(),
            ServiceMonitor {
                monitor_id: monitor_id.clone(),
                name: "History Watermark".to_owned(),
                target: crate::uptime_monitor::MonitorTarget::Https {
                    url: format!("{}/health", xp_test_fixtures::primary_api_url()),
                    method: crate::uptime_monitor::HttpMethod::Get,
                    accepted_statuses: vec![crate::uptime_monitor::StatusRange {
                        start: 200,
                        end: 299,
                    }],
                    body_contains: None,
                },
                interval_seconds: 60,
                observer_policy: ObserverPolicy {
                    mode: ObserverPolicyMode::Include,
                    node_ids: observer_set.clone(),
                },
                lifecycle: MonitorLifecycle::Active,
                revision: 1,
                revision_effective_at_unix_seconds: t_repo.saturating_sub(600),
            },
        );
        let local_repo_id = RepositoryNodeId::try_from(local_node_id.clone()).unwrap();
        let local_identity = RepositoryNodeIdentity::new(
            local_repo_id.clone(),
            Ed25519PublicKey::from_bytes([1; 32]).unwrap(),
            X25519PublicKey::from_bytes([2; 32]).unwrap(),
        )
        .unwrap();
        let mut membership = RepositoryMembership::new(vec![
            RepositoryMember::new(local_identity, RepositoryCapacity::default()).unwrap(),
        ])
        .unwrap();
        membership
            .mark_catch_up_complete(&local_repo_id, t_repo)
            .unwrap();
        membership.mark_ready(&local_repo_id, t_repo + 300).unwrap();
        store.state_mut().repository_membership = Some(membership);
    }

    let fetch_history = |observer_filter: Option<&str>| {
        let app = app.clone();
        let url = match observer_filter {
            Some(observer) => {
                format!("/api/admin/monitors/{monitor_id}/history?observer_id={observer}")
            }
            None => format!("/api/admin/monitors/{monitor_id}/history"),
        };
        async move {
            let response = app.oneshot(req_authed("GET", &url)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            body_json(response).await
        }
    };

    // 1. Local uptime store empty -> falls back to repository scheduled observation, ignoring gap.
    let body = fetch_history(None).await;
    assert_eq!(body["watermark_unix_seconds"], t_repo);
    assert!(body["freshness_seconds"].is_u64());

    let uptime = UptimeHandle::load(&config.data_dir).unwrap();
    // 2. Newer local ad-hoc observation must not advance the watermark.
    let mut ad_hoc = status_observation(
        &monitor_id,
        &observer_a,
        &observer_set,
        t_repo + 300,
        t_repo + 300,
        ObservationOutcome::Success,
    );
    ad_hoc.ad_hoc = true;
    uptime.record(ad_hoc).await.unwrap();
    assert_eq!(fetch_history(None).await["watermark_unix_seconds"], t_repo);

    // 3. Older local scheduled observation must not mask the newer repository observation.
    uptime
        .record(status_observation(
            &monitor_id,
            &observer_a,
            &observer_set,
            t_repo - 120,
            t_repo - 120,
            ObservationOutcome::Success,
        ))
        .await
        .unwrap();
    assert_eq!(fetch_history(None).await["watermark_unix_seconds"], t_repo);

    // 4. Newer local scheduled observation for observer B updates unfiltered only.
    uptime
        .record(status_observation(
            &monitor_id,
            &observer_b,
            &observer_set,
            t_repo + 120,
            t_repo + 120,
            ObservationOutcome::Success,
        ))
        .await
        .unwrap();
    assert_eq!(
        fetch_history(None).await["watermark_unix_seconds"],
        t_repo + 120
    );
    assert_eq!(
        fetch_history(Some(&observer_a)).await["watermark_unix_seconds"],
        t_repo
    );
}
