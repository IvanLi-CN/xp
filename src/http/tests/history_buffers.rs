use super::*;
use pretty_assertions::assert_eq;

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
