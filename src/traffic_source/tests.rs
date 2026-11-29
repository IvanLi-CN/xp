use super::*;
use crate::config::Config;

fn membership() -> LocalMembership {
    LocalMembership::new(
        xp_test_fixtures::primary_user_id(),
        xp_test_fixtures::primary_endpoint_id(),
    )
}

fn second_membership() -> LocalMembership {
    LocalMembership::new(
        xp_test_fixtures::secondary_user_id(),
        xp_test_fixtures::secondary_endpoint_id(),
    )
}

fn probe_membership() -> LocalMembership {
    LocalMembership::new(
        crate::endpoint_probe::PROBE_USER_ID,
        xp_test_fixtures::primary_endpoint_id(),
    )
}

fn test_config(xray_api_addr: &str) -> Config {
    let cli = <crate::config::Cli as clap::Parser>::try_parse_from([
        "xp",
        "--xray-api-addr",
        xray_api_addr,
        "--data-dir",
        "/tmp/xp-traffic-source-tests",
    ])
    .expect("test config parses");
    cli.config
}

#[test]
fn joins_reported_counters_onto_memberships() {
    let reported = xp_proxy_core::MembershipTrafficStats {
        user_id: xp_test_fixtures::primary_user_id().to_owned(),
        endpoint_id: xp_test_fixtures::primary_endpoint_id().to_owned(),
        uplink_total: 10,
        downlink_total: 20,
    };

    let totals = totals_for_memberships(&[membership(), second_membership()], &[reported]);

    assert_eq!(totals.len(), 2);
    assert_eq!(totals[0].uplink_total, 10);
    assert_eq!(totals[0].downlink_total, 20);
    // An untracked membership has no traffic yet: zero, not unknown.
    assert_eq!(totals[1].uplink_total, 0);
    assert_eq!(totals[1].downlink_total, 0);
}

#[test]
fn unknown_proxy_counters_never_invent_traffic() {
    // Same endpoint as the live membership, but a user this node does not serve.
    let unknown = xp_proxy_core::MembershipTrafficStats {
        user_id: xp_test_fixtures::secondary_user_id().to_owned(),
        endpoint_id: xp_test_fixtures::primary_endpoint_id().to_owned(),
        uplink_total: 900,
        downlink_total: 900,
    };

    let totals = totals_for_memberships(&[membership()], &[unknown]);

    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0].uplink_total, 0);
    assert_eq!(
        totals[0].user_id.as_deref(),
        Some(xp_test_fixtures::primary_user_id())
    );
}

#[test]
fn probe_membership_keeps_node_totals_without_a_user_identity() {
    let reported = xp_proxy_core::MembershipTrafficStats {
        user_id: crate::endpoint_probe::PROBE_USER_ID.to_owned(),
        endpoint_id: xp_test_fixtures::primary_endpoint_id().to_owned(),
        uplink_total: 7,
        downlink_total: 9,
    };

    let totals = totals_for_memberships(&[probe_membership()], &[reported]);

    assert_eq!(totals[0].uplink_total, 7);
    assert!(totals[0].is_probe);
    assert_eq!(totals[0].user_id, None);
}

#[test]
fn two_endpoints_of_one_user_stay_separate_rows() {
    let shared_user_other_endpoint = LocalMembership::new(
        xp_test_fixtures::primary_user_id(),
        xp_test_fixtures::secondary_endpoint_id(),
    );
    let primary = xp_proxy_core::MembershipTrafficStats {
        user_id: xp_test_fixtures::primary_user_id().to_owned(),
        endpoint_id: xp_test_fixtures::primary_endpoint_id().to_owned(),
        uplink_total: 1,
        downlink_total: 0,
    };
    let secondary = xp_proxy_core::MembershipTrafficStats {
        user_id: xp_test_fixtures::primary_user_id().to_owned(),
        endpoint_id: xp_test_fixtures::secondary_endpoint_id().to_owned(),
        uplink_total: 2,
        downlink_total: 0,
    };

    let totals = totals_for_memberships(
        &[membership(), shared_user_other_endpoint],
        &[primary, secondary],
    );

    assert_eq!(totals[0].uplink_total, 1);
    assert_eq!(totals[1].uplink_total, 2);
    // One user on two endpoints must never collapse into one row.
    assert_eq!(totals[0].user_id, totals[1].user_id);
    assert_ne!(totals[0].membership_key, totals[1].membership_key);
}

#[tokio::test]
async fn empty_membership_set_is_an_active_sample_with_no_totals() {
    let config = test_config("127.0.0.1:1");

    let sample = collect(&config, &[]).await.expect("empty sample is active");

    assert!(sample.sampling.is_active());
    assert!(sample.totals.is_empty());
    assert!(sample.is_complete());
}

#[tokio::test]
async fn unreachable_xray_reports_unavailable_without_totals() {
    let config = test_config("127.0.0.1:1");

    let sampling = collect(&config, &[membership()])
        .await
        .expect_err("closed port cannot produce a sample");

    assert_eq!(sampling.source, TrafficSource::Xray);
    assert_eq!(sampling.state, SamplingState::Unavailable);
    assert!(sampling.detail.is_some());
}

#[test]
fn sampling_states_serialize_as_snake_case() {
    let sampling = TrafficSampling::unsupported(TrafficSource::XpProxy, "no counters");
    let value = serde_json::to_value(&sampling).unwrap();
    assert_eq!(value["state"], "unsupported");
    assert_eq!(value["source"], "xp_proxy");
}

#[test]
fn degraded_samples_are_never_complete() {
    let sample = TrafficSample {
        sampling: TrafficSampling::unavailable(TrafficSource::Xray, "down"),
        totals: Vec::new(),
        unavailable_users: BTreeSet::new(),
        warnings: Vec::new(),
    };
    assert!(!sample.is_complete());
}

#[test]
fn legacy_sampling_state_decodes_without_detail() {
    let sampling: TrafficSampling = serde_json::from_value(serde_json::json!({
        "state": "active",
        "source": "xray"
    }))
    .unwrap();
    assert_eq!(sampling.detail, None);
    assert!(sampling.is_active());
}
