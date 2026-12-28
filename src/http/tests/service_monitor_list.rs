use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use serde_json::json;
use tower::util::ServiceExt;

use super::{
    ReconcileHandle, TempDir, app_with_config, body_json, req_authed, req_authed_json, test_config,
};
use crate::{
    uptime_monitor::{Observation, ObservationError, ObservationOutcome},
    uptime_runtime::UptimeHandle,
};

#[tokio::test]
async fn monitor_list_reports_incomplete_slot_instead_of_one_local_failure() {
    let tmp = TempDir::new().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let (app, _store, _resource_monitor) =
        app_with_config(&tmp, ReconcileHandle::noop(), config.clone());

    let created = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/monitors",
            json!({
                "name": "Example",
                "target": { "kind": "https", "url": "https://example.com/" },
                "interval_seconds": 60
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
    let local_node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
    let uptime = UptimeHandle::load(&config.data_dir).unwrap();
    uptime
        .record(Observation {
            monitor_id: monitor_id.clone(),
            revision: 1,
            observer_node_id: local_node_id.clone(),
            observer_set_node_ids: vec![
                local_node_id,
                "01JNODE0000000000000000002".to_owned(),
                "01JNODE0000000000000000003".to_owned(),
                "01JNODE0000000000000000004".to_owned(),
                "01JNODE0000000000000000005".to_owned(),
            ],
            expected_observer_count: 5,
            slot_unix_seconds: slot,
            observed_at_unix_seconds: now,
            outcome: ObservationOutcome::Failure,
            error: Some(ObservationError::TcpConnect),
            latency_ms: xp_test_fixtures::none(),
            status_code: None,
            packet_loss_percent: 0,
            ad_hoc: false,
        })
        .await
        .unwrap();

    let response = app
        .oneshot(req_authed("GET", "/api/admin/monitors"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let item = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["monitor_id"] == monitor_id.as_str())
        .expect("created monitor in list");
    assert_eq!(item["status"], "unknown");
    assert_eq!(item["quality"], "partial");
}
