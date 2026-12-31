//! The client projection endpoint: shape, parity with the Mihomo projection and the log.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::tests::{
    app_with, body_json, req_authed, req_authed_json, set_bootstrap_node_access_host,
};
use crate::reconcile::ReconcileHandle;

struct Fixture {
    user_id: String,
    token: String,
    node_id: String,
    ss2022_endpoint: String,
}

async fn fixture(app: &axum::Router) -> Fixture {
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/users",
            json!({ "display_name": "alice" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let user = body_json(res).await;
    let user_id = user["user_id"].as_str().unwrap().to_string();
    let token = user["subscription_token"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed("GET", "/api/admin/nodes"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let nodes = body_json(res).await;
    let node_id = nodes["items"][0]["node_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": node_id,
                "kind": "ss2022_2022_blake3_aes_128_gcm",
                "port": 8388
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let endpoint = body_json(res).await;
    let ss2022_endpoint = endpoint["endpoint_id"].as_str().unwrap().to_string();

    Fixture {
        user_id,
        token,
        node_id,
        ss2022_endpoint,
    }
}

async fn grant(app: &axum::Router, user_id: &str, endpoint_ids: &[&str]) {
    let items: Vec<Value> = endpoint_ids
        .iter()
        .map(|endpoint_id| json!({ "endpoint_id": endpoint_id }))
        .collect();
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "PUT",
            &format!("/api/admin/users/{user_id}/access"),
            json!({ "items": items }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    drop(res);
}

async fn pull(app: &axum::Router, token: &str) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(req_authed("GET", &format!("/api/sub/{token}/xp-client")))
        .await
        .unwrap();
    let status = res.status();
    if status != StatusCode::OK {
        return (status, Value::Null);
    }
    (status, body_json(res).await)
}

async fn text_body(res: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn projection_serves_the_membership_the_mihomo_projection_serves() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;
    grant(&app, &fixture.user_id, &[&fixture.ss2022_endpoint]).await;

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/sub/{}/xp-client", fixture.token),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let projection = body_json(res).await;
    assert_eq!(projection["schema_version"], 1);
    let endpoints = projection["endpoints"].as_array().unwrap();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0]["id"], fixture.ss2022_endpoint.as_str());
    assert_eq!(endpoints[0]["node_id"], fixture.node_id.as_str());
    assert!(
        endpoints[0]["node_name"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
    );
    assert_eq!(endpoints[0]["region"], "japan");
    assert_eq!(endpoints[0]["transport"]["kind"], "ss2022");
    assert_eq!(projection["policy"]["interval_secs"], 86_400);
    assert_eq!(projection["quota"]["read_only"], true);
    assert_eq!(projection["quota"]["usage_included"], false);
    assert_eq!(
        projection["quota"]["limits"][0]["node_id"],
        fixture.node_id.as_str()
    );
    // The bootstrap node runs without a shared budget, so the router shows "unlimited".
    assert_eq!(projection["quota"]["limits"][0]["quota_limit_bytes"], 0);

    let node_name = endpoints[0]["node_name"].as_str().unwrap();
    assert_eq!(endpoints[0]["name"], format!("{node_name}-ss"));
    assert!(
        !endpoints[0]["name"]
            .as_str()
            .unwrap()
            .contains(&fixture.ss2022_endpoint)
    );
    assert!(!endpoints[0]["name"].as_str().unwrap().starts_with("alice-"));

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/sub/{}/mihomo/provider", fixture.token),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let provider: Value = serde_yaml::from_str(&text_body(res).await).unwrap();
    let proxies = provider["proxies"].as_array().unwrap();
    assert_eq!(proxies.len(), endpoints.len());
    let mut mihomo_members: Vec<(String, String)> = proxies
        .iter()
        .map(|proxy| {
            let pname = proxy["name"].as_str().unwrap();
            let id = endpoints
                .iter()
                .map(|ep| ep["id"].as_str().unwrap())
                .find(|ep_id| pname.ends_with(&format!("-{ep_id}")))
                .expect("mihomo proxy name must match projection endpoint id")
                .to_owned();
            let server = proxy["server"].as_str().unwrap();
            let host = if server.parse::<std::net::Ipv6Addr>().is_ok() {
                format!("[{server}]")
            } else {
                server.to_owned()
            };
            let addr = format!("{host}:{}", proxy["port"].as_u64().unwrap());
            (addr, id)
        })
        .collect();
    let mut projection_members: Vec<(String, String)> = endpoints
        .iter()
        .map(|endpoint| {
            (
                endpoint["address"].as_str().unwrap().to_owned(),
                endpoint["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    mihomo_members.sort();
    projection_members.sort();
    assert_eq!(mihomo_members, projection_members);
}

#[tokio::test]
async fn projection_generation_is_stable_until_the_set_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;
    grant(&app, &fixture.user_id, &[&fixture.ss2022_endpoint]).await;

    let (_, first) = pull(&app, &fixture.token).await;
    let (_, second) = pull(&app, &fixture.token).await;
    let generation = first["generation"].as_str().unwrap();
    assert_eq!(generation.len(), 64);
    assert_eq!(second["generation"], first["generation"]);

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": fixture.node_id,
                "kind": "vless_reality_vision_tcp",
                "port": 8443,
                "transport": "vision_tcp"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let vless = body_json(res).await;
    let vless_endpoint = vless["endpoint_id"].as_str().unwrap().to_string();
    grant(
        &app,
        &fixture.user_id,
        &[&fixture.ss2022_endpoint, &vless_endpoint],
    )
    .await;

    let (_, moved) = pull(&app, &fixture.token).await;
    assert_ne!(moved["generation"], first["generation"]);
    let endpoints = moved["endpoints"].as_array().unwrap();
    assert_eq!(endpoints.len(), 2);
    let unreachable = endpoints
        .iter()
        .find(|endpoint| endpoint["id"] == vless_endpoint.as_str())
        .expect("the vision endpoint stays in the document");
    assert_eq!(unreachable["transport"]["kind"], "unsupported");
    assert!(
        unreachable["transport"]["reason"]
            .as_str()
            .unwrap()
            .contains("vision_tcp")
    );
}

#[tokio::test]
async fn projection_of_an_unknown_token_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, _store) = app_with(&tmp, ReconcileHandle::noop());
    let (status, _) = pull(&app, "sub_doesnotexist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn projection_without_memberships_is_an_empty_set_not_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;

    let (status, projection) = pull(&app, &fixture.token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(projection["endpoints"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn projection_logs_the_device_that_pulled_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;
    grant(&app, &fixture.user_id, &[&fixture.ss2022_endpoint]).await;

    let mut request: Request<Body> =
        req_authed("GET", &format!("/api/sub/{}/xp-client", fixture.token));
    request
        .headers_mut()
        .insert("x-xp-client-device", "router-1".parse().unwrap());
    request
        .headers_mut()
        .insert("x-xp-client-version", "0.1.0".parse().unwrap());
    let res = app.clone().oneshot(request).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    drop(res);

    let res = app
        .clone()
        .oneshot(req_authed(
            "GET",
            &format!("/api/admin/users/{}/devices", fixture.user_id),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let devices = body["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["device_id"], "router-1");
    assert_eq!(devices[0]["version"], "0.1.0");
    assert!(
        devices[0]["last_success_at"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );

    let res = app
        .oneshot(req_authed("GET", "/api/admin/users/nobody/devices"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

const SHARED_PROJECTION: &str =
    include_str!("../../docs/specs/managed-client/fixtures/projection-v1.json");

/// Fields a rendered projection or transport may omit when absent.
const OPTIONAL_FIELDS: &[&str] = &[
    "cert_pin_sha256",
    "obfs_password",
    "preferred_selected",
    "region",
];

/// Compares one object's field names against the shared fixture.
///
/// Values differ per user and per endpoint, so the field names and their nesting are the
/// contract: a field either side adds or drops on its own is what this catches.
fn assert_keys(got: &Value, expected: &Value, path: &str, optional: &[&str]) {
    let (Value::Object(got), Value::Object(want)) = (got, expected) else {
        panic!("{path} is not an object");
    };
    for key in got.keys() {
        assert!(
            want.contains_key(key),
            "{path}.{key} is rendered but the shared fixture does not name it"
        );
    }
    for key in want.keys() {
        assert!(
            got.contains_key(key) || optional.contains(&key.as_str()),
            "{path}.{key} is missing; the shared fixture names it"
        );
    }
}

fn transport_keys(document: &Value, kind: &str) -> Vec<String> {
    let endpoint = document["endpoints"]
        .as_array()
        .expect("endpoints")
        .iter()
        .find(|endpoint| endpoint["transport"]["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} endpoint in the document"));
    let mut keys: Vec<String> = endpoint["transport"]
        .as_object()
        .expect("transport object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

#[tokio::test]
async fn projection_shape_matches_the_shared_fixture() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": fixture.node_id,
                "kind": "hysteria2",
                "port": 8443,
                "tls_mode": "self_signed",
                "obfs_enabled": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let hysteria2_endpoint = created["endpoint_id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": fixture.node_id,
                "kind": "vless_reality_vision_tcp",
                "port": 443
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let reality_endpoint = created["endpoint_id"].as_str().unwrap().to_string();

    // vision_tcp is the one shape this client cannot dial: the document must say so instead of
    // dropping the entry, and the fixture is what fixes that field set.
    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": fixture.node_id,
                "kind": "vless_reality_vision_tcp",
                "port": 8444,
                "transport": "vision_tcp"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let created = body_json(res).await;
    let unsupported_endpoint = created["endpoint_id"].as_str().unwrap().to_string();

    grant(
        &app,
        &fixture.user_id,
        &[
            &fixture.ss2022_endpoint,
            &hysteria2_endpoint,
            &reality_endpoint,
            &unsupported_endpoint,
        ],
    )
    .await;

    let (status, rendered) = pull(&app, &fixture.token).await;
    assert_eq!(status, StatusCode::OK);
    let shared: Value = serde_json::from_str(SHARED_PROJECTION).expect("fixture parses");
    // The document, not only its transports: policy, quota and the endpoint entries are part of
    // the same contract, and a field only one side knows about is how the two drift apart.
    assert_keys(&rendered, &shared, "projection", &[]);
    assert_keys(
        &rendered["policy"],
        &shared["policy"],
        "policy",
        OPTIONAL_FIELDS,
    );
    assert_keys(&rendered["quota"], &shared["quota"], "quota", &[]);
    let limit = &rendered["quota"]["limits"][0];
    let fixture_limit = &shared["quota"]["limits"][0];
    assert_keys(limit, fixture_limit, "quota.limits[0]", &[]);
    assert_keys(
        &limit["quota_reset"],
        &fixture_limit["quota_reset"],
        "quota.limits[0].quota_reset",
        &[],
    );
    let endpoints = rendered["endpoints"].as_array().expect("endpoints");
    let fixture_endpoints = shared["endpoints"].as_array().expect("fixture endpoints");
    assert_eq!(endpoints.len(), 4, "one entry per granted endpoint");
    for (index, endpoint) in endpoints.iter().enumerate() {
        assert_keys(
            endpoint,
            &fixture_endpoints[0],
            &format!("endpoints[{index}]"),
            OPTIONAL_FIELDS,
        );
        assert_eq!(endpoint["node_id"], fixture.node_id.as_str());
        assert!(
            endpoint["node_name"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
        );
    }
    for kind in ["reality", "ss2022", "hysteria2", "unsupported"] {
        let expected = transport_keys(&shared, kind);
        let got = transport_keys(&rendered, kind);
        for key in &got {
            assert!(
                expected.contains(key),
                "{kind} renders {key}, which the shared fixture does not name"
            );
        }
        for key in &expected {
            if OPTIONAL_FIELDS.contains(&key.as_str()) {
                continue;
            }
            assert!(
                got.contains(key),
                "{kind} must always render {key}, as the shared fixture does"
            );
        }
    }
}

#[tokio::test]
async fn projection_includes_region_only_for_valid_egress_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;
    grant(&app, &fixture.user_id, &[&fixture.ss2022_endpoint]).await;

    let (_, seeded_probe) = pull(&app, &fixture.token).await;
    assert_eq!(seeded_probe["endpoints"][0]["region"], "japan");

    {
        let mut s = store.lock().await;
        s.state_mut().node_egress_probes.remove(&fixture.node_id);
        s.save().unwrap();
    }
    let (_, without_probe) = pull(&app, &fixture.token).await;
    assert!(without_probe["endpoints"][0].get("region").is_none());

    let mut valid_probe = crate::state::NodeEgressProbeState {
        subscription_region: crate::state::NodeSubscriptionRegion::Us,
        last_success_at: Some(xp_test_fixtures::baseline_timestamp().to_owned()),
        ..Default::default()
    };
    {
        let note =
            crate::state::encode_node_egress_probe_compat_note(&fixture.node_id, &valid_probe)
                .unwrap();
        let mut s = store.lock().await;
        s.apply_command_and_save(crate::state::DesiredStateCommand::CompatNoop { note })
            .unwrap();
    }
    let (_, with_probe) = pull(&app, &fixture.token).await;
    assert_eq!(with_probe["endpoints"][0]["region"], "us");

    valid_probe.classification_invalidated_at =
        Some(xp_test_fixtures::recent_timestamp().to_owned());
    {
        let note =
            crate::state::encode_node_egress_probe_compat_note(&fixture.node_id, &valid_probe)
                .unwrap();
        let mut s = store.lock().await;
        s.apply_command_and_save(crate::state::DesiredStateCommand::CompatNoop { note })
            .unwrap();
    }
    let (_, invalidated) = pull(&app, &fixture.token).await;
    assert!(invalidated["endpoints"][0].get("region").is_none());
}

#[tokio::test]
async fn projection_uses_concise_default_names_and_prioritizes_supported_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;

    let create = |body: Value| {
        let app = app.clone();
        async move {
            let res = app
                .oneshot(req_authed_json("POST", "/api/admin/endpoints", body))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            body_json(res).await["endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };
    let vision_id = create(json!({
        "node_id": fixture.node_id,
        "kind": "vless_reality_vision_tcp",
        "port": 8444,
        "transport": "vision_tcp"
    }))
    .await;
    let xhttp_id = create(json!({
        "node_id": fixture.node_id,
        "kind": "vless_reality_vision_tcp",
        "port": 443
    }))
    .await;
    let hy2_id = create(json!({
        "node_id": fixture.node_id,
        "kind": "hysteria2",
        "port": 8443,
        "tls_mode": "self_signed",
        "obfs_enabled": true
    }))
    .await;

    grant(
        &app,
        &fixture.user_id,
        &[&fixture.ss2022_endpoint, &vision_id, &xhttp_id, &hy2_id],
    )
    .await;

    let (status, projection) = pull(&app, &fixture.token).await;
    assert_eq!(status, StatusCode::OK);
    let eps = projection["endpoints"].as_array().unwrap();
    let node_name = eps[0]["node_name"].as_str().unwrap().to_owned();
    let name_of = |id: &str| {
        eps.iter()
            .find(|ep| ep["id"] == id)
            .and_then(|ep| ep["name"].as_str())
            .unwrap()
            .to_owned()
    };
    assert_eq!(name_of(&xhttp_id), format!("{node_name}-reality"));
    assert_eq!(name_of(&vision_id), format!("{node_name}-reality-2"));
    assert_eq!(name_of(&hy2_id), format!("{node_name}-hy2"));
    assert_eq!(name_of(&fixture.ss2022_endpoint), format!("{node_name}-ss"));
}

#[tokio::test]
async fn projection_preserves_custom_endpoint_tags_without_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;

    let create_ss = |port: u16| {
        let app = app.clone();
        let node_id = fixture.node_id.clone();
        async move {
            let res = app
                .oneshot(req_authed_json(
                    "POST",
                    "/api/admin/endpoints",
                    json!({
                        "node_id": node_id,
                        "kind": "ss2022_2022_blake3_aes_128_gcm",
                        "port": port
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            body_json(res).await["endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };
    let custom_vip = create_ss(8389).await;
    let custom_ss_name = create_ss(8390).await;
    let reserved_drop = create_ss(8391).await;
    let reserved_probe = create_ss(8392).await;

    let node_name = {
        let mut s = store.lock().await;
        let node_name = s.state().nodes[&fixture.node_id].node_name.clone();
        s.state_mut().endpoints.get_mut(&custom_vip).unwrap().tag = "hk-vip".to_owned();
        s.state_mut()
            .endpoints
            .get_mut(&custom_ss_name)
            .unwrap()
            .tag = format!("{node_name}-ss");
        s.state_mut().endpoints.get_mut(&reserved_drop).unwrap().tag = "REJECT-DROP".to_owned();
        s.state_mut()
            .endpoints
            .get_mut(&reserved_probe)
            .unwrap()
            .tag = "__xp_direct__".to_owned();
        s.save().unwrap();
        node_name
    };

    grant(
        &app,
        &fixture.user_id,
        &[
            &fixture.ss2022_endpoint,
            &custom_vip,
            &custom_ss_name,
            &reserved_drop,
            &reserved_probe,
        ],
    )
    .await;

    let (status, projection) = pull(&app, &fixture.token).await;
    assert_eq!(status, StatusCode::OK);
    let eps = projection["endpoints"].as_array().unwrap();
    let name_of = |id: &str| {
        eps.iter()
            .find(|ep| ep["id"] == id)
            .and_then(|ep| ep["name"].as_str())
            .unwrap()
            .to_owned()
    };
    assert_eq!(name_of(&custom_vip), "hk-vip");
    assert_eq!(name_of(&custom_ss_name), format!("{node_name}-ss"));
    assert_eq!(name_of(&reserved_drop), format!("{node_name}-REJECT-DROP"));
    assert_eq!(
        name_of(&reserved_probe),
        format!("{node_name}-__xp_direct__")
    );
    assert_eq!(
        name_of(&fixture.ss2022_endpoint),
        format!("{node_name}-ss-2")
    );

    // An unrelated same-named node with a smaller node_id must not rename visible endpoints
    // or churn this user's projection generation.
    let gen_before = projection["generation"].as_str().unwrap().to_owned();
    {
        let mut s = store.lock().await;
        let mut other = s.state().nodes[&fixture.node_id].clone();
        other.node_id = "0000000000000000000000000A".to_owned();
        s.state_mut().nodes.insert(other.node_id.clone(), other);
        s.save().unwrap();
    }
    let (status, after) = pull(&app, &fixture.token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["generation"], gen_before);
    assert_eq!(
        after["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .find(|ep| ep["id"] == fixture.ss2022_endpoint.as_str())
            .unwrap()["name"],
        format!("{node_name}-ss-2")
    );
}

const SHARED_VLAN_PROJECTION: &str =
    include_str!("../../docs/specs/managed-client/fixtures/projection-v1-vlan.json");

#[tokio::test]
async fn projection_with_peer_key_matches_dual_fixture_and_tracks_generation() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let tmp = tempfile::tempdir().unwrap();
    let (app, store) = app_with(&tmp, ReconcileHandle::noop());
    set_bootstrap_node_access_host(&store, "example.com").await;
    let fixture = fixture(&app).await;

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": fixture.node_id,
                "kind": "hysteria2",
                "port": 8443,
                "tls_mode": "self_signed",
                "advertise_host": "cdn.hy2.example.test"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let hy2_ep = body_json(res).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = app
        .clone()
        .oneshot(req_authed_json(
            "POST",
            "/api/admin/endpoints",
            json!({
                "node_id": fixture.node_id,
                "kind": "vless_reality_vision_tcp",
                "port": 443
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let xhttp_ep = body_json(res).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_string();

    grant(
        &app,
        &fixture.user_id,
        &[&fixture.ss2022_endpoint, &hy2_ep, &xhttp_ep],
    )
    .await;

    let key_mac = URL_SAFE_NO_PAD.encode([1u8; 32]);
    let key_router = URL_SAFE_NO_PAD.encode([2u8; 32]);

    // Malformed peer key omits virtual_lans without failing pull.
    let mut bad_req = req_authed("GET", &format!("/api/sub/{}/xp-client", fixture.token));
    bad_req
        .headers_mut()
        .insert("x-xp-client-peer-key", "not-a-valid-key".parse().unwrap());
    let res = app.clone().oneshot(bad_req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bad_doc = body_json(res).await;
    assert!(bad_doc.get("virtual_lans").is_none());

    // Valid peer key before approval returns empty virtual_lans array.
    let mut req = req_authed("GET", &format!("/api/sub/{}/xp-client", fixture.token));
    req.headers_mut()
        .insert("x-xp-client-peer-key", key_mac.parse().unwrap());
    req.headers_mut()
        .insert("x-xp-client-peer-name", "My MacBook".parse().unwrap());
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let before = body_json(res).await;
    assert_eq!(before["virtual_lans"], json!([]));

    // Seed Virtual LAN + mac peer (exporting /24) + router peer (exporting /24).
    {
        let mut s = store.lock().await;
        crate::state::DesiredStateCommand::CreateVirtualLan {
            vlan: crate::domain::VirtualLan {
                vlan_id: "vlan-home".into(),
                name: "Home LAN".into(),
                virtual_ipv4_cidr: Some("100.64.10.0/29".into()),
                virtual_ipv6_cidr: Some("fd7a:115c:a1e0:10::/120".into()),
                hub_node_id: fixture.node_id.clone(),
                payload_mtu: 1380,
            },
        }
        .apply(s.state_mut())
        .unwrap();
        crate::state::DesiredStateCommand::CreateVirtualLanPeer {
            peer: crate::domain::VirtualLanPeer {
                peer_id: "peer-mac".into(),
                vlan_id: "vlan-home".into(),
                user_id: fixture.user_id.clone(),
                public_key: key_mac.clone(),
                name: "macbook".into(),
                virtual_ipv4: None,
                virtual_ipv6: None,
                exported_subnets: vec![crate::domain::ExportedSubnet {
                    cidr: "192.168.31.0/24".into(),
                    label: Some("ignored-on-self".into()),
                    snat_mode: crate::domain::ExportedSubnetSnatMode::Masquerade,
                }],
            },
        }
        .apply(s.state_mut())
        .unwrap();
        crate::state::DesiredStateCommand::CreateVirtualLanPeer {
            peer: crate::domain::VirtualLanPeer {
                peer_id: "peer-router".into(),
                vlan_id: "vlan-home".into(),
                user_id: fixture.user_id.clone(),
                public_key: key_router,
                name: "office-router".into(),
                virtual_ipv4: None,
                virtual_ipv6: None,
                exported_subnets: vec![crate::domain::ExportedSubnet {
                    cidr: "10.10.0.0/24".into(),
                    label: None,
                    snat_mode: crate::domain::ExportedSubnetSnatMode::PreserveSource,
                }],
            },
        }
        .apply(s.state_mut())
        .unwrap();
        s.save().unwrap();
    }

    let mut req = req_authed("GET", &format!("/api/sub/{}/xp-client", fixture.token));
    req.headers_mut()
        .insert("x-xp-client-peer-key", key_mac.parse().unwrap());
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let after = body_json(res).await;
    assert_ne!(after["generation"], before["generation"]);

    let shared_vlan: Value = serde_json::from_str(SHARED_VLAN_PROJECTION).unwrap();
    assert_keys(&after, &shared_vlan, "projection", &[]);
    let got_vlan = &after["virtual_lans"][0];
    let want_vlan = &shared_vlan["virtual_lans"][0];
    assert_keys(got_vlan, want_vlan, "virtual_lans[0]", &[]);
    assert_keys(
        &got_vlan["exported_subnets"][0],
        &want_vlan["exported_subnets"][0],
        "virtual_lans[0].exported_subnets[0]",
        &[],
    );
    assert_keys(
        &got_vlan["remote_subnets"][0],
        &want_vlan["remote_subnets"][0],
        "virtual_lans[0].remote_subnets[0]",
        &[],
    );
    assert_eq!(got_vlan["hub_endpoint_ids"], json!([xhttp_ep, hy2_ep]));
    assert_eq!(got_vlan["remote_subnets"][0]["label"], "office-router");
}
