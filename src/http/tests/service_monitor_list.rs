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
    assert_eq!(item["quality"], "partial");
    assert_eq!(item["stale"], false);
    assert_eq!(detail["partial"], true);
    assert!(
        detail["unreachable_node_ids"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty())
    );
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
    assert_eq!(item["quality"], "partial");
    assert_eq!(item["stale"], false);
    assert_eq!(detail["partial"], true);
    assert_list_matches_detail(&item, &detail);
}

#[tokio::test]
async fn monitor_status_marks_unreachable_remote_observer_partial() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let local_node_id = ClusterMetadata::load(tmp.path()).unwrap().node_id;
    let remote_id = xp_test_fixtures::identifier_ulid_a().to_owned();
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertNode {
            node: crate::domain::Node {
                node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
                node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
                access_host: xp_test_fixtures::label_empty().to_owned(),
                api_base_url: xp_test_fixtures::label_empty().to_owned(),
                quota_limit_bytes: 0,
                quota_reset: crate::domain::NodeQuotaReset::default(),
            },
            join_session: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let observer_set = vec![local_node_id.clone(), remote_id.clone()];
    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Remote observer",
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
    let monitor_id = body_json(created).await["monitor_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let now = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let slot = now / 60 * 60;
    let uptime = UptimeHandle::load(&config.data_dir).unwrap();
    uptime
        .record(status_observation(
            &monitor_id,
            &local_node_id,
            &observer_set,
            slot,
            now,
            ObservationOutcome::Success,
        ))
        .await
        .unwrap();

    let detail = detail_status(&app, &monitor_id).await;
    assert_eq!(detail["partial"], true);
    assert_eq!(detail["unreachable_node_ids"], json!([remote_id]));
    let item = list_monitor(&app, &monitor_id).await;
    assert_eq!(item["partial"], true);
    assert_list_matches_detail(&item, &detail);
}

#[tokio::test]
async fn monitor_status_bounds_remote_observer_fanout_deadline() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let local_node_id = ClusterMetadata::load(tmp.path()).unwrap().node_id;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _stream = stream;
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            });
        }
    });
    let remote_ids: Vec<String> = (0..17)
        .map(|index| format!("01K000000000000000000000{index:02}"))
        .collect();
    {
        let mut store = store.lock().await;
        for remote_id in &remote_ids {
            crate::state::DesiredStateCommand::UpsertNode {
                node: node_with_api_base(
                    remote_id,
                    xp_test_fixtures::label_empty(),
                    &format!("https://{addr}"),
                ),
                join_session: None,
            }
            .apply(store.state_mut())
            .unwrap();
        }
    }
    let mut observer_set = vec![local_node_id.clone()];
    observer_set.extend(remote_ids.iter().cloned());
    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Hanging observer",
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
    let monitor_id = body_json(created).await["monitor_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let started = std::time::Instant::now();
    let response = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/monitors/{monitor_id}/status"),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["partial"], true);
    assert_eq!(body["unreachable_node_ids"], json!(remote_ids));
    assert!(started.elapsed() < std::time::Duration::from_millis(1_100));
    accept_task.abort();
}

#[tokio::test]
async fn monitor_list_shares_remote_observer_fanout_deadline() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let local_node_id = ClusterMetadata::load(tmp.path()).unwrap().node_id;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _stream = stream;
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            });
        }
    });
    let remote_id = xp_test_fixtures::identifier_ulid_a().to_owned();
    {
        let mut store = store.lock().await;
        crate::state::DesiredStateCommand::UpsertNode {
            node: node_with_api_base(
                xp_test_fixtures::identifier_ulid_a(),
                xp_test_fixtures::label_empty(),
                &format!("https://{addr}"),
            ),
            join_session: None,
        }
        .apply(store.state_mut())
        .unwrap();
    }
    let observer_set = vec![local_node_id, remote_id.clone()];
    for index in 0..17 {
        let created = app
            .clone()
            .oneshot(req_authed_json(
                "POST",
                "/api/admin/monitors",
                json!({
                    "name": format!("List hanging observer {index}"),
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
    }

    let started = std::time::Instant::now();
    let response = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/monitors"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 17);
    for item in items {
        assert_eq!(item["partial"], true);
        assert_eq!(item["unreachable_node_ids"], json!([remote_id.clone()]));
    }
    assert!(started.elapsed() < std::time::Duration::from_millis(1_100));
    accept_task.abort();
}

#[tokio::test]
async fn internal_local_monitor_observations_requires_signed_request_and_returns_local_rows() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, _store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let cluster = ClusterMetadata::load(tmp.path()).unwrap();
    let ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let ca_key_pem = cluster
        .read_cluster_ca_key_pem(tmp.path())
        .unwrap()
        .expect("cluster CA key");
    let monitor_id = xp_test_fixtures::identifier_ulid_e().to_owned();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slot = now / 60 * 60;
    let uptime = UptimeHandle::load(&config.data_dir).unwrap();
    uptime
        .record(status_observation(
            &monitor_id,
            &cluster.node_id,
            std::slice::from_ref(&cluster.node_id),
            slot,
            now,
            ObservationOutcome::Success,
        ))
        .await
        .unwrap();

    let uri: axum::http::Uri = format!(
        "/api/admin/_internal/monitors/{monitor_id}/observations/local?start={}&end={}",
        now.saturating_sub(120),
        now
    )
    .parse()
    .unwrap();
    let unsigned = app
        .clone()
        .oneshot(req("GET", &uri.to_string()))
        .await
        .unwrap();
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);

    let context = crate::internal_auth::RequestContext::now(
        crate::internal_auth::InternalRoute::MeshV2,
        &cluster.cluster_id,
        &cluster.node_id,
        &cluster.node_id,
        new_ulid_string(),
    );
    let mut headers = axum::http::HeaderMap::new();
    crate::internal_auth::sign_request_v2(
        &ca_key_pem,
        &ca_pem,
        &axum::http::Method::GET,
        &uri,
        None,
        &[],
        &context,
        &mut headers,
    )
    .unwrap();
    let mut request = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    request.headers_mut().extend(headers);
    let signed = app.oneshot(request).await.unwrap();
    assert_eq!(signed.status(), StatusCode::OK);
    let body = body_json(signed).await;
    assert_eq!(body["monitor_id"], monitor_id);
    assert_eq!(body["node_id"], cluster.node_id);
    assert_eq!(body["observations"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn monitor_history_counts_local_observer_slots_and_ignores_ad_hoc_watermark() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let local_node_id = ClusterMetadata::load(tmp.path()).unwrap().node_id;
    let remote_id = xp_test_fixtures::identifier_ulid_a().to_owned();
    let observer_set = vec![local_node_id.clone(), remote_id];
    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Local history",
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
    let monitor_id = body_json(created).await["monitor_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let monitor = store.lock().await.get_service_monitor(&monitor_id).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slot = now / 60 * 60 - 300;
    let uptime = UptimeHandle::load(&config.data_dir).unwrap();
    for (offset, outcome) in [
        (0, ObservationOutcome::Success),
        (60, ObservationOutcome::Failure),
    ] {
        uptime
            .record(status_observation(
                &monitor_id,
                &local_node_id,
                &observer_set,
                slot + offset,
                slot + offset,
                outcome,
            ))
            .await
            .unwrap();
    }
    let mut ad_hoc = status_observation(
        &monitor_id,
        &local_node_id,
        &observer_set,
        slot + 120,
        slot + 120,
        ObservationOutcome::Success,
    );
    ad_hoc.ad_hoc = true;
    uptime.record(ad_hoc).await.unwrap();
    uptime
        .record_capture_gap(
            &monitor,
            local_node_id.clone(),
            observer_set.clone(),
            slot + 120,
        )
        .await
        .unwrap();

    let response = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!(
                "/api/admin/monitors/{monitor_id}/history?from={}&to={}",
                slot,
                slot + 120
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let points = body["points"].as_array().unwrap();
    assert_eq!(points.len(), 3);
    assert_eq!(points[0]["rollup"]["expected"], 1);
    assert_eq!(points[1]["rollup"]["expected"], 1);
    assert_eq!(points[2]["rollup"]["expected"], 1);
    assert_eq!(points[2]["rollup"]["executed"], 0);
    assert_eq!(body["quality"], "partial");
    assert_eq!(body["gaps"].as_array().unwrap().len(), 1);
    assert_eq!(body["watermark_unix_seconds"], json!(slot + 60));

    let rejected = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!(
                "/api/admin/monitors/{monitor_id}/history?from={}&to={}&observer_id={}",
                slot,
                slot + 120,
                observer_set[1]
            ),
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn monitor_history_marks_partial_when_buffer_eviction_removes_scheduled_slots() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let local_node_id = ClusterMetadata::load(tmp.path()).unwrap().node_id;
    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Evicted history",
                "target": {
                    "kind": "https",
                    "url": format!("{}/health", xp_test_fixtures::primary_api_url()),
                },
                "interval_seconds": 60,
                "observer_policy": {
                    "mode": "include",
                    "node_ids": [local_node_id.clone()],
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let monitor_id = body_json(created).await["monitor_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slot = now / 60 * 60 - 300;
    {
        let mut store = store.lock().await;
        let monitor = store
            .state_mut()
            .service_monitors
            .get_mut(&monitor_id)
            .unwrap();
        monitor.revision_effective_at_unix_seconds = slot;
    }
    let uptime = UptimeHandle::load(&config.data_dir).unwrap();
    uptime.set_buffer_max_entries_for_test(3).await;
    for offset in [0, 60, 120, 180, 240] {
        uptime
            .record(status_observation(
                &monitor_id,
                &local_node_id,
                std::slice::from_ref(&local_node_id),
                slot + offset,
                slot + offset,
                ObservationOutcome::Success,
            ))
            .await
            .unwrap();
    }
    let buffer_status = uptime.buffer_status().await.unwrap();
    assert_eq!(buffer_status.entries, 3);
    assert_eq!(buffer_status.dropped_oldest_total, 2);

    let response = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!(
                "/api/admin/monitors/{monitor_id}/history?from={}&to={}",
                slot,
                slot + 240
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["quality"], "partial");
    assert_eq!(body["gaps"].as_array().unwrap().len(), 2);
    let points = body["points"].as_array().unwrap();
    assert_eq!(points.len(), 5);
    let expected: u64 = points
        .iter()
        .map(|point| point["rollup"]["expected"].as_u64().unwrap())
        .sum();
    let executed: u64 = points
        .iter()
        .map(|point| point["rollup"]["executed"].as_u64().unwrap())
        .sum();
    assert_eq!(expected, 5);
    assert_eq!(executed, 3);
    assert_eq!(body["coverage_percent"], json!(60.0));
}

#[tokio::test]
async fn monitor_history_skips_schedule_expected_slots_when_local_node_is_excluded() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());
    let remote_id = xp_test_fixtures::identifier_ulid_a().to_owned();
    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Remote-only observer",
                "target": {
                    "kind": "https",
                    "url": format!("{}/health", xp_test_fixtures::primary_api_url()),
                },
                "interval_seconds": 60,
                "observer_policy": {
                    "mode": "include",
                    "node_ids": [remote_id],
                }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let monitor_id = body_json(created).await["monitor_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slot = now / 60 * 60 - 300;
    {
        let mut store = store.lock().await;
        let monitor = store
            .state_mut()
            .service_monitors
            .get_mut(&monitor_id)
            .unwrap();
        monitor.revision_effective_at_unix_seconds = slot;
    }

    let response = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!(
                "/api/admin/monitors/{monitor_id}/history?from={}&to={}",
                slot,
                slot + 240
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["quality"], "local_only");
    assert_eq!(body["coverage_percent"], serde_json::Value::Null);
    assert!(body["gaps"].as_array().unwrap().is_empty());
    assert!(
        body["points"]
            .as_array()
            .unwrap()
            .iter()
            .all(|point| point["rollup"]["expected"] == 0)
    );
}
