use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use chrono::DateTime;
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tower::util::ServiceExt;

use super::super::{ReconcileHandle, app_with};

const PUBLIC_PATH: &str = "/api/public/metrics/v1/xp";

fn request(method: Method, uri: &str, origin: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    builder.body(Body::empty()).unwrap()
}

fn preflight(uri: &str, origin: &str) -> Request<Body> {
    Request::builder()
        .method(Method::OPTIONS)
        .uri(uri)
        .header(header::ORIGIN, origin)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .unwrap()
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn assert_exact_keys(value: &Value, keys: &[&str]) {
    let object = value.as_object().expect("object");
    let mut actual = object.keys().map(String::as_str).collect::<Vec<_>>();
    actual.sort_unstable();
    let mut expected = keys.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn anonymous_endpoint_serves_bounded_xp_status() {
    let tmp = TempDir::new().unwrap();
    let (app, _store) = app_with(&tmp, ReconcileHandle::noop());
    let response = app
        .oneshot(request(Method::GET, PUBLIC_PATH, Some("https://ivanli.cc")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some("https://ivanli.cc")
    );

    let body = body_json(response).await;
    assert_exact_keys(&body, &["kind", "observed_at", "nodes", "traffic_24h"]);
    assert_eq!(body["kind"], "xp");
    let observed_at = body["observed_at"].as_str().expect("observed_at");
    assert!(DateTime::parse_from_rfc3339(observed_at).is_ok());

    let nodes = body["nodes"].as_array().expect("nodes");
    assert_eq!(nodes.len(), 1);
    assert_exact_keys(&nodes[0], &["name", "uptime_24h", "components_24h"]);
    assert!(
        nodes[0]["name"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
    );
    assert_eq!(nodes[0]["uptime_24h"].as_array().map(Vec::len), Some(24));
    for status in nodes[0]["uptime_24h"].as_array().unwrap() {
        assert!(matches!(
            status.as_str(),
            Some("up" | "degraded" | "down" | "unknown")
        ));
    }
    let components = nodes[0]["components_24h"]
        .as_array()
        .expect("components_24h");
    assert_eq!(components.len(), 24);
    for hour in components {
        let hour = hour.as_array().expect("hour components");
        for component in hour {
            assert_exact_keys(component, &["name", "status"]);
            assert!(matches!(
                component["name"].as_str(),
                Some("xp" | "xray" | "xp_proxy" | "cloudflared" | "ddns")
            ));
            assert!(matches!(
                component["status"].as_str(),
                Some("up" | "degraded" | "down" | "unknown")
            ));
        }
    }

    let traffic = body["traffic_24h"].as_array().expect("traffic_24h");
    assert_eq!(traffic.len(), 24);
    for hour in traffic {
        assert_exact_keys(hour, &["start_at", "total_bytes", "complete"]);
        assert!(
            hour["start_at"]
                .as_str()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .is_some()
        );
        assert!(hour["total_bytes"].is_null() || hour["total_bytes"].is_u64());
        assert!(hour["complete"].is_boolean());
    }
    let serialized = body.to_string();
    for forbidden in ["node_id", "api_base_url", "access_host", "user_id"] {
        assert!(!serialized.contains(forbidden), "{forbidden} must not leak");
    }
}

#[tokio::test]
async fn blog_origins_are_limited_to_the_public_xp_metrics_route() {
    let tmp = TempDir::new().unwrap();
    let (app, _store) = app_with(&tmp, ReconcileHandle::noop());

    for origin in ["https://ivanli.cc", "https://console.ivanli.cc"] {
        let response = app
            .clone()
            .oneshot(preflight(PUBLIC_PATH, origin))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{origin}");
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some(origin)
        );
    }

    let rejected_origin = app
        .clone()
        .oneshot(preflight(PUBLIC_PATH, "https://unknown.example"))
        .await
        .unwrap();
    assert_eq!(rejected_origin.status(), StatusCode::FORBIDDEN);

    let other_route = app
        .oneshot(request(
            Method::GET,
            "/api/health",
            Some("https://ivanli.cc"),
        ))
        .await
        .unwrap();
    assert_eq!(other_route.status(), StatusCode::FORBIDDEN);
}
