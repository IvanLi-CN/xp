use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn tcp_connections_compact_projection_uses_the_shared_grid() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
    let endpoint_id = xp_test_fixtures::endpoint_id_fixture584().to_owned();
    let endpoint_tag = xp_test_fixtures::endpoint_tag_fixture585().to_owned();
    {
        let mut store = store.lock().await;
        let node = Node {
            node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
            node_name: xp_test_fixtures::label_tcp_node().to_owned(),
            access_host: xp_test_fixtures::label_empty().to_owned(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            quota_limit_bytes: 0,
            quota_reset: NodeQuotaReset::default(),
        };
        DesiredStateCommand::UpsertNode {
            node,
            join_session: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let endpoint = crate::domain::Endpoint {
            endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
            node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
            tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8388,
            meta: json!({}),
        };
        DesiredStateCommand::UpsertEndpoint {
            endpoint,
            expected: None,
        }
        .apply(store.state_mut())
        .unwrap();
        let minute = crate::tcp_connection_usage::floor_minute(chrono::Utc::now())
            - chrono::Duration::minutes(1);
        store
            .record_tcp_connection_usage_samples(
                minute,
                true,
                None,
                &[crate::tcp_connection_usage::TcpConnectionMinuteSample {
                    node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                    endpoint_id: xp_test_fixtures::endpoint_id_fixture584().to_owned(),
                    endpoint_tag: xp_test_fixtures::endpoint_tag_fixture585().to_owned(),
                    port: 8388,
                    count: 2,
                }],
            )
            .unwrap();
    }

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
    let counts = series["count"].as_array().expect("count");
    assert_eq!(counts.last(), Some(&json!(2)));
    assert_eq!(
        counts
            .iter()
            .filter(|value| value.as_u64().unwrap_or_default() != 0)
            .count(),
        1
    );
    assert_eq!(series["start"], 0);
    assert_eq!(json["total"]["at"], json!([]));

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let legacy = body_json(res).await;
    assert!(legacy.get("series_encoding").is_none());
    assert!(legacy["total"]["points"].is_array());

    let res = app
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/nodes/{node_id}/tcp-connections?window=24h&series=rows"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn node_tcp_connections_local_long_window_returns_compact_history() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    let node_id = {
        let store = store.lock().await;
        store
            .state()
            .nodes
            .keys()
            .next()
            .cloned()
            .expect("bootstrap node")
    };

    for window in ["30d", "90d"] {
        let res = app
            .clone()
            .oneshot(req_authed(
                "GET",
                &format!(
                    "/api/admin/nodes/{node_id}/tcp-connections?window={window}&series=compact"
                ),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let json = body_json(res).await;
        assert_eq!(json["window"], window);
        assert_eq!(json["series_encoding"], "compact");
        assert!(json["per_endpoint_series"].as_array().unwrap().is_empty());
        assert!(json["endpoints"].is_array());
        for field in ["window_start", "window_end"] {
            let value = json[field].as_str().expect("window timestamp");
            assert!(chrono::DateTime::parse_from_rfc3339(value).is_ok());
        }
        assert_eq!(json["quality"], "partial");
    }
}

#[test]
fn long_tcp_windows_coarsen_explicit_resolution_to_daily() {
    use crate::http::tcp_connections::{HistoryWindow, RequestedResolution};
    use crate::tcp_connection_history::Resolution;

    assert_eq!(
        RequestedResolution::Minute.resolve(HistoryWindow::Days7),
        Some(Resolution::FiveMinute)
    );
    for window in [HistoryWindow::Days30, HistoryWindow::Days90] {
        assert_eq!(
            RequestedResolution::Minute.resolve(window),
            Some(Resolution::Daily)
        );
        assert_eq!(
            RequestedResolution::FiveMinute.resolve(window),
            Some(Resolution::Daily)
        );
    }
}
