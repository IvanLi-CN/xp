use super::super::run_quota_tick_at;
use super::{RecordingState, start_server, stat_name, test_store_init};
use crate::{
    config::Config,
    domain::{EndpointKind, Node, NodeQuotaReset},
    reconcile::ReconcileHandle,
    state::{DesiredStateCommand, JsonSnapshotStore, membership_key, membership_xray_email},
};
use chrono::{DateTime, Utc};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;

async fn quota_fixture_xray(
    tmp: &std::path::Path,
    addr: SocketAddr,
    user_count: usize,
) -> (
    Config,
    Arc<Mutex<JsonSnapshotStore>>,
    Vec<(String, String, String)>,
) {
    let (config, store) = test_store_init(tmp, addr, true);
    let mut memberships = Vec::new();
    {
        let mut store = store.lock().await;
        let node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
        store
            .upsert_node(Node {
                node_id: xp_test_fixtures::identifier_ulid_d().to_owned(),
                node_name: xp_test_fixtures::label_node1_variant2().to_owned(),
                access_host: xp_test_fixtures::label_empty().to_owned(),
                api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
                quota_limit_bytes: 1024 * 1024 * 1024,
                quota_reset: NodeQuotaReset::Monthly {
                    day_of_month: 1,
                    tz_offset_minutes: Some(0),
                },
            })
            .unwrap();
        for index in 0..user_count {
            let user = store.create_user(format!("user{index}"), None).unwrap();
            let endpoint = store
                .create_endpoint(
                    node_id.clone(),
                    EndpointKind::Ss2022_2022Blake3Aes128Gcm,
                    8388 + index as u16,
                    serde_json::json!({}),
                )
                .unwrap();
            DesiredStateCommand::ReplaceUserAccess {
                user_id: user.user_id.clone(),
                endpoint_ids: vec![endpoint.endpoint_id.clone()],
            }
            .apply(store.state_mut())
            .unwrap();
            memberships.push((
                user.user_id.clone(),
                endpoint.endpoint_id.clone(),
                membership_xray_email(&user.user_id, &endpoint.endpoint_id),
            ));
        }
        store.save().unwrap();
    }
    (config, store, memberships)
}

#[tokio::test]
async fn partial_xray_read_keeps_only_the_unreadable_membership_on_durable_usage() {
    let state = Arc::new(Mutex::new(RecordingState::default()));
    let (addr, shutdown) = start_server(state.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let (config, store, memberships) = quota_fixture_xray(tmp.path(), addr, 2).await;
    let (first_user, first_endpoint, first_email) = memberships[0].clone();
    let (second_user, second_endpoint, second_email) = memberships[1].clone();
    let first_membership = membership_key(&first_user, &first_endpoint);
    let second_membership = membership_key(&second_user, &second_endpoint);

    {
        let mut st = state.lock().await;
        st.stats.insert(stat_name(&first_email, "uplink"), 100);
        st.stats.insert(stat_name(&first_email, "downlink"), 0);
        st.stats.insert(stat_name(&second_email, "uplink"), 200);
        st.stats.insert(stat_name(&second_email, "downlink"), 0);
    }
    let reconcile = ReconcileHandle::noop();
    let now = DateTime::parse_from_rfc3339("2026-02-10T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    run_quota_tick_at(now, &config, &store, &reconcile)
        .await
        .unwrap();

    // The second membership becomes unreadable; only the first one should advance.
    {
        let mut st = state.lock().await;
        st.stats.insert(stat_name(&first_email, "uplink"), 300);
        st.failing_stat_prefix = Some(format!("user>>>{second_email}>>>traffic"));
    }
    run_quota_tick_at(
        now + chrono::Duration::minutes(1),
        &config,
        &store,
        &reconcile,
    )
    .await
    .unwrap();

    let store_guard = store.lock().await;
    assert_eq!(
        store_guard
            .get_membership_usage(&first_membership)
            .unwrap()
            .used_bytes,
        300
    );
    assert_eq!(
        store_guard
            .get_membership_usage(&second_membership)
            .unwrap()
            .used_bytes,
        200
    );
    drop(store_guard);

    let _ = shutdown.send(());
}
