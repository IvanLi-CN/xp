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
