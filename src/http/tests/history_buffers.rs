use super::*;
use pretty_assertions::assert_eq;
use std::time::{Duration, Instant};

#[tokio::test]
async fn history_buffers_admin_bounds_remote_fanout_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let (addr, accept_task) = super::support::spawn_hanging_listener().await;
    let remote_ids: Vec<String> = (0..25)
        .map(|index| format!("01K000000000000000000000{index:02}"))
        .collect();
    {
        let mut store = store.lock().await;
        for remote_id in &remote_ids {
            let node = super::support::node_with_api_base(
                remote_id,
                xp_test_fixtures::label_empty(),
                &format!("https://{addr}"),
            );
            DesiredStateCommand::UpsertNode {
                node,
                join_session: None,
            }
            .apply(store.state_mut())
            .unwrap();
        }
    }

    let started = Instant::now();
    let response = app
        .oneshot(req_authed("GET", "/api/admin/history-buffers"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["partial"], true);
    assert_eq!(body["unreachable_node_ids"], json!(remote_ids));
    // 25 targets at concurrency 8 span four waves; per-call 500ms budgets would take ~2s,
    // while the shared 500ms budget finishes near 500ms. Keep a wide wall-clock margin.
    assert!(started.elapsed() < Duration::from_millis(1_100));
    accept_task.abort();
}

#[tokio::test]
async fn history_buffers_admin_degrades_when_tcp_cache_is_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let app = app(&tmp);
    crate::tcp_connection_history::clear_buffer_cache_for(tmp.path());

    let response = app
        .oneshot(req_authed("GET", "/api/admin/history-buffers"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["partial"], false);
    let stores = body["items"][0]["buffers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|buffer| buffer["store"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(stores, vec!["uptime", "resource"]);
}
