use super::*;
use pretty_assertions::assert_eq;
use std::time::{Duration, Instant};

fn node_with_api_base(node_id: &str, access_host: &str, api_base_url: &str) -> Node {
    Node {
        node_id: node_id.to_owned(),
        node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
        access_host: access_host.to_owned(),
        api_base_url: api_base_url.to_owned(),
        quota_limit_bytes: 0,
        quota_reset: NodeQuotaReset::default(),
    }
}

#[tokio::test]
async fn history_buffers_admin_bounds_remote_fanout_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _stream = stream;
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        }
    });
    let remote_ids: Vec<String> = (0..17)
        .map(|index| format!("01K000000000000000000000{index:02}"))
        .collect();
    {
        let mut store = store.lock().await;
        for remote_id in &remote_ids {
            let node = node_with_api_base(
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
    assert!(started.elapsed() < Duration::from_millis(250));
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
