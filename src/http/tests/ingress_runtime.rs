use super::*;
use crate::http::{health_xray_json, ingress_disables_xray};
use crate::node_runtime::{IngressRuntimeSnapshot, RuntimeStatus};
use pretty_assertions::assert_eq;

fn ingress(runtime: &str) -> IngressRuntimeSnapshot {
    IngressRuntimeSnapshot {
        runtime: runtime.to_string(),
        status: RuntimeStatus::Unknown,
        last_ok_at: None,
        last_fail_at: None,
        down_since: None,
        consecutive_failures: 0,
        generation: None,
        generation_state: None,
        last_error: None,
    }
}

#[test]
fn only_xp_proxy_disables_the_xray_health_projection() {
    assert!(ingress_disables_xray(Some(&ingress("xp-proxy"))));
    assert!(!ingress_disables_xray(Some(&ingress("xray"))));
    assert!(!ingress_disables_xray(None));
}

#[tokio::test]
async fn health_is_200_and_includes_xray_fields() {
    let tmp = TempDir::new().unwrap();
    let app = app(&tmp);

    let res = app
        .clone()
        .oneshot(req("GET", "/api/health"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let body = body_json(res).await;
    assert_eq!(body.get("status").and_then(|v| v.as_str()), Some("ok"));

    let xray = body.get("xray").expect("missing xray field");
    assert!(xray.get("status").is_some());
    assert!(xray.get("last_ok_at").is_some());
    assert!(xray.get("last_fail_at").is_some());
    assert!(xray.get("down_since").is_some());
    assert!(xray.get("consecutive_failures").is_some());
    assert!(xray.get("recoveries_observed").is_some());
    assert!(xray.get("restart_attempts").is_some());
    assert!(xray.get("restart_backoff_secs").is_some());
    assert!(xray.get("automatic_restart_enabled").is_some());
    let ingress = body
        .get("ingress_runtime")
        .and_then(Value::as_object)
        .expect("ingress_runtime object");
    assert!(valid_ingress_runtime(ingress));

    let cloudflared = body.get("cloudflared").expect("missing cloudflared field");
    assert!(cloudflared.get("status").is_some());
    assert!(cloudflared.get("last_ok_at").is_some());
    assert!(cloudflared.get("last_fail_at").is_some());
    assert!(cloudflared.get("down_since").is_some());
    assert!(cloudflared.get("consecutive_failures").is_some());
    assert!(cloudflared.get("recoveries_observed").is_some());
    assert!(cloudflared.get("restart_attempts").is_some());
    assert!(cloudflared.get("restart_backoff_secs").is_some());
    assert!(cloudflared.get("automatic_restart_enabled").is_some());
}

#[test]
fn disabled_ingress_clears_xray_failure_telemetry() {
    let snapshot = crate::xray_supervisor::XrayHealthSnapshot {
        status: crate::xray_supervisor::XrayStatus::Down,
        last_fail_at: Some(chrono::Utc::now()),
        down_since: Some(chrono::Utc::now()),
        consecutive_failures: 5,
        restart_attempts: 2,
        automatic_restart_enabled: true,
        ..Default::default()
    };

    let body = health_xray_json(&snapshot, true);
    assert_eq!(body["status"], "disabled");
    assert_eq!(body["consecutive_failures"], 0);
    assert_eq!(body["restart_attempts"], 0);
    assert!(body["last_fail_at"].is_null());
    assert!(body["down_since"].is_null());
    assert_eq!(body["automatic_restart_enabled"], false);
}
