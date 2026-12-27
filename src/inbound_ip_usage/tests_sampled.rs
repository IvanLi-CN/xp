use super::*;

#[test]
fn legacy_single_node_global_fallback_serves_repository_samples() {
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut bitmap = zero_bitmap();
    set_bit(&mut bitmap, MINUTES_WINDOW - 1, true);
    let mut usage = PersistedInboundIpUsage {
        latest_minute: Some(rfc3339_minute(minute0)),
        sampled_minutes: bitmap.clone(),
        ..PersistedInboundIpUsage::default()
    };
    usage.memberships.insert(
        "u1::e1".to_string(),
        PersistedInboundIpMembership {
            user_id: "u1".to_string(),
            node_id: xp_test_fixtures::label_n1().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint2().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint2().to_owned(),
            ips: BTreeMap::from([(
                "203.0.113.7".to_string(),
                PersistedInboundIpRecord {
                    bitmap,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    let samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].minute, rfc3339_minute(minute0));
    assert_eq!(samples[0].count, 1);
    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_node2())
            .is_empty()
    );
}

#[derive(Debug, Default)]
struct LocalGeoLookup;

impl GeoLookup for LocalGeoLookup {
    fn lookup(&self, _ip: &str) -> PersistedInboundIpGeo {
        PersistedInboundIpGeo::default()
    }
}

fn node_sample_a(ip: &str) -> InboundIpMinuteSample {
    InboundIpMinuteSample {
        membership_key: "u1::e1".to_string(),
        user_id: "u1".to_string(),
        node_id: xp_test_fixtures::label_n1().to_owned(),
        endpoint_id: xp_test_fixtures::label_endpoint2().to_owned(),
        endpoint_tag: xp_test_fixtures::label_endpoint2().to_owned(),
        ips: vec![ip.to_string()],
    }
}

fn node_sample_b(ip: &str) -> InboundIpMinuteSample {
    InboundIpMinuteSample {
        membership_key: "u1::e2".to_string(),
        user_id: "u1".to_string(),
        node_id: xp_test_fixtures::label_node2().to_owned(),
        endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
        endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
        ips: vec![ip.to_string()],
    }
}

fn sample_minute() -> DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn empty_samples_do_not_fabricate_per_node_minutes_in_multi_node_store() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = LocalGeoLookup;
    let minute0 = sample_minute();
    let minute1 = minute0 + Duration::minutes(1);
    usage.record_minute_samples(
        minute0,
        false,
        &[node_sample_a("203.0.113.7"), node_sample_b("203.0.113.8")],
        &resolver,
        true,
    );
    usage.record_minute_samples(minute1, false, &[], &resolver, true);
    for node_id in [
        xp_test_fixtures::label_n1(),
        xp_test_fixtures::label_node2(),
    ] {
        let bitmap = &usage.sampled_minutes_by_node[node_id];
        assert!(
            !get_bit(bitmap, MINUTES_WINDOW - 1),
            "empty samples must not mark {node_id} sampled"
        );
    }
}

#[test]
fn clear_node_removes_sampled_bitmap_and_memberships() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = LocalGeoLookup;
    let minute0 = sample_minute();
    usage.record_minute_samples(
        minute0,
        false,
        &[node_sample_a("203.0.113.7"), node_sample_b("203.0.113.8")],
        &resolver,
        true,
    );
    assert!(usage.clear_node(xp_test_fixtures::label_n1()));
    assert!(
        !usage
            .memberships
            .values()
            .any(|membership| membership.node_id == xp_test_fixtures::label_n1())
    );
    assert!(
        !usage
            .sampled_minutes_by_node
            .contains_key(xp_test_fixtures::label_n1())
    );
    assert!(
        usage
            .sampled_minutes_by_node
            .contains_key(xp_test_fixtures::label_node2())
    );
    assert!(!usage.clear_node(xp_test_fixtures::label_n1()));
}

#[test]
fn normalize_prunes_stale_sampled_bitmap_nodes() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = LocalGeoLookup;
    let minute0 = sample_minute();
    usage.record_minute_samples(
        minute0,
        false,
        &[node_sample_a("203.0.113.7"), node_sample_b("203.0.113.8")],
        &resolver,
        true,
    );
    let allowed = BTreeSet::from(["u1::e1".to_string()]);
    assert!(usage.normalize(&allowed));
    assert!(
        usage
            .sampled_minutes_by_node
            .contains_key(xp_test_fixtures::label_n1())
    );
    assert!(
        !usage
            .sampled_minutes_by_node
            .contains_key(xp_test_fixtures::label_node2())
    );
}
