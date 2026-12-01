use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn tcp_connections_compact_projection_uses_the_shared_grid() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let (node_id, endpoint_id, endpoint_tag) = {
        let mut store = store.lock().await;
        let node_id = store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node");
        let endpoint = store
            .create_endpoint(
                node_id.clone(),
                EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                8388,
                json!({}),
            )
            .unwrap();
        let minute = crate::tcp_connection_usage::floor_minute(chrono::Utc::now())
            - chrono::Duration::minutes(1);
        store
            .record_tcp_connection_usage_samples(
                minute,
                true,
                None,
                &[crate::tcp_connection_usage::TcpConnectionMinuteSample {
                    node_id: node_id.clone(),
                    endpoint_id: endpoint.endpoint_id.clone(),
                    endpoint_tag: endpoint.tag.clone(),
                    port: endpoint.port,
                    count: 2,
                }],
            )
            .unwrap();
        (node_id, endpoint.endpoint_id, endpoint.tag)
    };

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&series=compact"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["series_encoding"], "compact");
    assert_eq!(json["series_grid"]["step_seconds"], 60);
    assert_eq!(json["resolution"], "1m");
    assert!(json["total"].get("points").is_none());
    assert!(json["total"]["at"].is_array());
    assert!(json["total"].get("min").is_none());
    assert!(json["truncated_buckets"].is_array());
    let series = json["per_endpoint_series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["endpoint_id"] == endpoint_id)
        .expect("compact endpoint series");
    assert_eq!(series["endpoint_tag"], endpoint_tag);
    assert!(series.get("series").is_none());
    assert!(series["count"].is_array());
    assert!(series["start"].is_u64());

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&series=rows"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}
