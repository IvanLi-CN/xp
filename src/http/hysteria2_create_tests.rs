use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use super::tests::{
    app_with, body_json, req_authed, req_authed_json, set_bootstrap_node_access_host,
};
use crate::reconcile::ReconcileHandle;

#[tokio::test]
async fn create_hysteria2_endpoint_generates_self_signed_material() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "hy2.example.test").await;
    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap();
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
              "node_id": node_id,
              "kind": "hysteria2",
              "port": 8443,
              "tls_mode": "self_signed",
              "obfs_enabled": true,
              "bandwidth": { "up_mbps": 100, "down_mbps": 100 }
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    assert_eq!(created["kind"], "hysteria2");
    assert!(created["meta"]["cert_pin_sha256"].is_string());
    assert!(created["meta"]["cert_pem"].is_string());
    assert!(created["meta"].get("key_pem").is_none());
    assert!(created["meta"]["obfs_password"].is_string());
}
