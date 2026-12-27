use super::*;

#[derive(Debug, Default)]
struct TestGeoLookup;

impl GeoLookup for TestGeoLookup {
    fn lookup(&self, _ip: &str) -> PersistedInboundIpGeo {
        PersistedInboundIpGeo::default()
    }
}

fn sample(
    membership_key: &str,
    user_id: &str,
    _node_id: &str,
    _endpoint_id: &str,
    _endpoint_tag: &str,
    ips: &[&str],
) -> InboundIpMinuteSample {
    match membership_key {
        "u1::e1" => InboundIpMinuteSample {
            membership_key: membership_key.to_string(),
            user_id: user_id.to_string(),
            node_id: xp_test_fixtures::label_n1().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint2().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint2().to_owned(),
            ips: ips.iter().map(|ip| (*ip).to_string()).collect(),
        },
        "u2::e2" => InboundIpMinuteSample {
            membership_key: membership_key.to_string(),
            user_id: user_id.to_string(),
            node_id: xp_test_fixtures::label_n1().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
            ips: ips.iter().map(|ip| (*ip).to_string()).collect(),
        },
        _ => panic!("unknown inbound IP fixture membership: {membership_key}"),
    }
}

fn sample_node_b(ip: &str) -> InboundIpMinuteSample {
    InboundIpMinuteSample {
        membership_key: "u1::e2".to_string(),
        user_id: "u1".to_string(),
        node_id: xp_test_fixtures::label_node2().to_owned(),
        endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
        endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
        ips: vec![ip.to_string()],
    }
}

#[derive(Debug, Default)]
struct FixedGeoLookup;

impl GeoLookup for FixedGeoLookup {
    fn lookup(&self, ip: &str) -> PersistedInboundIpGeo {
        if ip == "8.8.8.8" {
            PersistedInboundIpGeo {
                country: "US".to_string(),
                region: "CA".to_string(),
                city: "Mountain View".to_string(),
                operator: "Google LLC".to_string(),
            }
        } else {
            PersistedInboundIpGeo::default()
        }
    }
}

#[test]
fn format_region_prefers_city_when_region_is_only_a_subdivision_code() {
    let geo = PersistedInboundIpGeo {
        country: "DE".to_string(),
        region: "HH".to_string(),
        city: "Hamburg".to_string(),
        operator: String::new(),
    };
    assert_eq!(format_region(&geo), "DE Hamburg (HH)");

    let geo = PersistedInboundIpGeo {
        country: "US".to_string(),
        region: "California".to_string(),
        city: "Mountain View".to_string(),
        operator: String::new(),
    };
    assert_eq!(format_region(&geo), "US California");
}

#[test]
fn geo_lookup_reuses_persisted_geo_across_memberships() {
    let mut usage = PersistedInboundIpUsage::default();
    let seed = FixedGeoLookup;
    let noop = TestGeoLookup;

    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);

    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["8.8.8.8"])],
        &seed,
        true,
    );
    let cached = usage.memberships["u1::e1"].ips["8.8.8.8"].geo.clone();
    assert!(!geo_is_default(&cached));

    // The same IP seen under a new membership should not trigger another lookup, and should
    // reuse the persisted geo from the existing record.
    assert!(
        usage
            .collect_lookup_candidates(
                minute1,
                &[sample("u2::e2", "u2", "n1", "e2", "ep-2", &["8.8.8.8"],)]
            )
            .is_empty()
    );

    usage.record_minute_samples(
        minute1,
        false,
        &[sample("u2::e2", "u2", "n1", "e2", "ep-2", &["8.8.8.8"])],
        &noop,
        true,
    );
    assert_eq!(usage.memberships["u2::e2"].ips["8.8.8.8"].geo, cached);
}

#[test]
fn geo_lookup_can_be_disabled_to_avoid_reusing_persisted_geo() {
    let mut usage = PersistedInboundIpUsage::default();
    let seed = FixedGeoLookup;
    let noop = TestGeoLookup;

    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);

    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["8.8.8.8"])],
        &seed,
        true,
    );
    assert!(!geo_is_default(
        &usage.memberships["u1::e1"].ips["8.8.8.8"].geo
    ));

    // When geo is disabled, new memberships should not copy persisted geo.
    usage.record_minute_samples(
        minute1,
        false,
        &[sample("u2::e2", "u2", "n1", "e2", "ep-2", &["8.8.8.8"])],
        &noop,
        false,
    );
    assert!(geo_is_default(
        &usage.memberships["u2::e2"].ips["8.8.8.8"].geo
    ));
}

#[test]
fn collect_lookup_candidates_includes_geo_after_full_window_shift() {
    let mut usage = PersistedInboundIpUsage::default();
    let seed = FixedGeoLookup;

    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute_far = minute0 + Duration::minutes(MINUTES_WINDOW as i64);

    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["8.8.8.8"])],
        &seed,
        true,
    );
    assert!(!geo_is_default(
        &usage.memberships["u1::e1"].ips["8.8.8.8"].geo
    ));

    // After shifting a full window, the old bitmap drops out and the record will be pruned
    // during `advance_to_minute()`. Candidate selection must treat the geo as missing and
    // request a fresh prime for the new minute.
    let candidates = usage.collect_lookup_candidates(
        minute_far,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["8.8.8.8"])],
    );
    assert_eq!(candidates, vec!["8.8.8.8".to_string()]);
}

#[test]
fn collect_lookup_candidates_filters_non_global_ips() {
    let usage = PersistedInboundIpUsage::default();
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let candidates = usage.collect_lookup_candidates(
        minute0,
        &[sample(
            "u1::e1",
            "u1",
            "n1",
            "e1",
            "ep-1",
            &["10.0.0.1", "203.0.113.7", "8.8.8.8"],
        )],
    );
    assert_eq!(candidates, vec!["8.8.8.8".to_string()]);
}

#[test]
fn record_and_shift_bitmap_window() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);

    assert!(usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    ));
    assert_eq!(usage.memberships["u1::e1"].ips["203.0.113.7"].minutes, 1);

    assert!(usage.record_minute_samples(
        minute1,
        false,
        &[sample(
            "u1::e1",
            "u1",
            "n1",
            "e1",
            "ep-1",
            &["203.0.113.7", "203.0.113.8"],
        )],
        &resolver,
        true,
    ));
    let record = &usage.memberships["u1::e1"].ips["203.0.113.7"];
    assert_eq!(record.minutes, 2);
    assert!(get_bit(&record.bitmap, MINUTES_WINDOW - 1));
    assert!(get_bit(&record.bitmap, MINUTES_WINDOW - 2));
    assert_eq!(usage.memberships["u1::e1"].ips["203.0.113.8"].minutes, 1);
}

#[test]
fn repository_samples_include_sampled_empty_minutes() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let minute2 = minute1 + Duration::minutes(1);

    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_n1())
            .is_empty()
    );
    usage.record_minute_samples(minute0, false, &[], &resolver, true);
    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_n1())
            .iter()
            .map(|sample| sample.count)
            .collect::<Vec<_>>()
            == vec![0]
    );

    usage.record_minute_samples(
        minute1,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );
    usage.record_minute_samples(minute2, false, &[], &resolver, true);

    let samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(samples.len(), 3);
    assert_eq!(samples[0].minute, rfc3339_minute(minute0));
    assert_eq!(
        samples
            .iter()
            .map(|sample| sample.count)
            .collect::<Vec<_>>(),
        [0, 1, 0]
    );
}

#[test]
fn repository_samples_isolate_nodes_after_shared_store_samples() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let node_a = xp_test_fixtures::label_n1().to_owned();
    let node_b = xp_test_fixtures::label_node2().to_owned();
    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );
    usage.record_minute_samples(
        minute1,
        false,
        &[sample_node_b("203.0.113.8")],
        &resolver,
        true,
    );
    let a = usage.repository_samples_for_node(&node_a);
    let b = usage.repository_samples_for_node(&node_b);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].minute, rfc3339_minute(minute0));
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].minute, rfc3339_minute(minute1));
}

#[test]
fn persisted_sampled_bitmaps_accept_legacy_arrays_and_emit_base64() {
    let mut sampled = vec![0u8; BITMAP_BYTES];
    sampled[BITMAP_BYTES - 1] |= 0x80;
    let mut node = vec![0u8; BITMAP_BYTES];
    node[BITMAP_BYTES - 2] |= 0x80;
    let legacy = serde_json::json!({
        "schema_version": INBOUND_IP_USAGE_SCHEMA_VERSION,
        "generated_at": "",
        "minutes_window": MINUTES_WINDOW,
        "sampled_minutes": sampled,
        "sampled_minutes_by_node": {xp_test_fixtures::label_n1(): node},
        "memberships": {},
    });
    let parsed: PersistedInboundIpUsage = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed.sampled_minutes.len(), BITMAP_BYTES);
    assert!(get_bit(&parsed.sampled_minutes, MINUTES_WINDOW - 1));
    assert_eq!(
        parsed.sampled_minutes_by_node[xp_test_fixtures::label_n1()].len(),
        BITMAP_BYTES
    );
    assert!(get_bit(
        &parsed.sampled_minutes_by_node[xp_test_fixtures::label_n1()],
        MINUTES_WINDOW - 9
    ));
    let encoded = serde_json::to_value(&parsed).unwrap();
    assert!(encoded["sampled_minutes"].is_string());
    assert!(encoded["sampled_minutes_by_node"][xp_test_fixtures::label_n1()].is_string());
    let round_trip: PersistedInboundIpUsage = serde_json::from_value(encoded).unwrap();
    assert_eq!(round_trip, parsed);
}

#[test]
fn legacy_multi_node_store_seeds_per_node_sampled_history() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let mut global = zero_bitmap();
    set_bit(&mut global, MINUTES_WINDOW - 1, true);
    usage.latest_minute = Some(rfc3339_minute(minute0));
    usage.sampled_minutes = global;
    let mut node_a = zero_bitmap();
    set_bit(&mut node_a, MINUTES_WINDOW - 1, true);
    let mut node_b = zero_bitmap();
    set_bit(&mut node_b, MINUTES_WINDOW - 2, true);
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
                    bitmap: node_a,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    usage.memberships.insert(
        "u1::e2".to_string(),
        PersistedInboundIpMembership {
            user_id: "u1".to_string(),
            node_id: xp_test_fixtures::label_node2().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
            ips: BTreeMap::from([(
                "203.0.113.8".to_string(),
                PersistedInboundIpRecord {
                    bitmap: node_b,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    let changed = usage.record_minute_samples(
        minute1,
        false,
        &[
            sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.9"]),
            sample_node_b("203.0.113.10"),
        ],
        &resolver,
        true,
    );
    assert!(changed);
    let node_a_bitmap = &usage.sampled_minutes_by_node[xp_test_fixtures::label_n1()];
    assert!(get_bit(node_a_bitmap, MINUTES_WINDOW - 2));
    assert!(get_bit(node_a_bitmap, MINUTES_WINDOW - 1));
    assert!(!get_bit(node_a_bitmap, MINUTES_WINDOW - 3));
    let node_b_bitmap = &usage.sampled_minutes_by_node[xp_test_fixtures::label_node2()];
    assert!(get_bit(node_b_bitmap, MINUTES_WINDOW - 3));
    assert!(get_bit(node_b_bitmap, MINUTES_WINDOW - 1));
    assert!(!get_bit(node_b_bitmap, MINUTES_WINDOW - 2));
}

#[test]
fn legacy_json_normalize_seeds_per_node_sampled_history() {
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let mut node_a = zero_bitmap();
    set_bit(&mut node_a, MINUTES_WINDOW - 1, true);
    let mut node_b = zero_bitmap();
    set_bit(&mut node_b, MINUTES_WINDOW - 1, true);
    let mut usage = PersistedInboundIpUsage {
        latest_minute: Some(rfc3339_minute(minute0)),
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
                    bitmap: node_a,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    usage.memberships.insert(
        "u1::e2".to_string(),
        PersistedInboundIpMembership {
            user_id: "u1".to_string(),
            node_id: xp_test_fixtures::label_node2().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
            ips: BTreeMap::from([(
                "203.0.113.8".to_string(),
                PersistedInboundIpRecord {
                    bitmap: node_b,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    let mut legacy = serde_json::to_value(&usage).unwrap();
    legacy.as_object_mut().unwrap().remove("sampled_minutes");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("sampled_minutes_by_node");
    let mut parsed: PersistedInboundIpUsage = serde_json::from_value(legacy).unwrap();
    assert!(parsed.sampled_minutes.is_empty());
    assert!(parsed.sampled_minutes_by_node.is_empty());
    let allowed = parsed.memberships.keys().cloned().collect::<BTreeSet<_>>();
    assert!(parsed.normalize(&allowed));
    assert!(get_bit(
        &parsed.sampled_minutes_by_node[xp_test_fixtures::label_n1()],
        MINUTES_WINDOW - 1
    ));
    assert!(get_bit(
        &parsed.sampled_minutes_by_node[xp_test_fixtures::label_node2()],
        MINUTES_WINDOW - 1
    ));
    let resolver = TestGeoLookup;
    parsed.record_minute_samples(
        minute1,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.9"])],
        &resolver,
        true,
    );
    let node_b_samples = parsed.repository_samples_for_node(xp_test_fixtures::label_node2());
    assert_eq!(node_b_samples.len(), 1);
    assert_eq!(node_b_samples[0].minute, rfc3339_minute(minute0));
    assert_eq!(node_b_samples[0].count, 1);
}

#[test]
fn normalize_prunes_stale_node_before_seeding_sampled_history() {
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut node_a = zero_bitmap();
    set_bit(&mut node_a, MINUTES_WINDOW - 1, true);
    let mut node_b = zero_bitmap();
    set_bit(&mut node_b, MINUTES_WINDOW - 2, true);
    let mut usage = PersistedInboundIpUsage {
        latest_minute: Some(rfc3339_minute(minute0)),
        ..PersistedInboundIpUsage::default()
    };
    {
        let mut global = zero_bitmap();
        set_bit(&mut global, MINUTES_WINDOW - 1, true);
        set_bit(&mut global, MINUTES_WINDOW - 2, true);
        usage.sampled_minutes = global;
    }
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
                    bitmap: node_a,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    usage.memberships.insert(
        "u1::e2".to_string(),
        PersistedInboundIpMembership {
            user_id: "u1".to_string(),
            node_id: xp_test_fixtures::label_node2().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
            ips: BTreeMap::from([(
                "203.0.113.8".to_string(),
                PersistedInboundIpRecord {
                    bitmap: node_b,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    let allowed = BTreeSet::from(["u1::e1".to_string()]);
    assert!(usage.normalize(&allowed));
    let bitmap = &usage.sampled_minutes_by_node[xp_test_fixtures::label_n1()];
    assert!(get_bit(bitmap, MINUTES_WINDOW - 1));
    assert!(!get_bit(bitmap, MINUTES_WINDOW - 2));
    assert!(!get_bit(&usage.sampled_minutes, MINUTES_WINDOW - 2));
    let samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].minute, rfc3339_minute(minute0));
}

#[test]
fn repository_samples_do_not_leak_global_or_invalid_bitmaps_across_nodes() {
    let mut usage = PersistedInboundIpUsage::default();
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut record_bitmap = zero_bitmap();
    set_bit(&mut record_bitmap, MINUTES_WINDOW - 1, true);
    usage.latest_minute = Some(rfc3339_minute(minute0));
    usage.sampled_minutes = vec![1u8];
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
                    bitmap: record_bitmap,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    let node_a = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(node_a.len(), 1);
    assert_eq!(node_a[0].count, 1);
    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_node2())
            .is_empty()
    );
    usage.sampled_minutes = {
        let mut bitmap = zero_bitmap();
        set_bit(&mut bitmap, MINUTES_WINDOW - 1, true);
        bitmap
    };
    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_node2())
            .is_empty()
    );
}

#[test]
fn repository_samples_guard_multi_node_and_invalid_per_node_bitmaps() {
    let mut usage = PersistedInboundIpUsage::default();
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    usage.latest_minute = Some(rfc3339_minute(minute0));
    let mut node_a = zero_bitmap();
    set_bit(&mut node_a, MINUTES_WINDOW - 1, true);
    let mut node_b = zero_bitmap();
    set_bit(&mut node_b, MINUTES_WINDOW - 2, true);
    let mut global = zero_bitmap();
    set_bit(&mut global, MINUTES_WINDOW - 1, true);
    set_bit(&mut global, MINUTES_WINDOW - 2, true);
    usage.sampled_minutes = global.clone();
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
                    bitmap: node_a,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    usage.memberships.insert(
        "u1::e2".to_string(),
        PersistedInboundIpMembership {
            user_id: "u1".to_string(),
            node_id: xp_test_fixtures::label_node2().to_owned(),
            endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
            endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
            ips: BTreeMap::from([(
                "203.0.113.8".to_string(),
                PersistedInboundIpRecord {
                    bitmap: node_b,
                    minutes: 1,
                    first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    last_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z().to_owned(),
                    geo: PersistedInboundIpGeo::default(),
                },
            )]),
        },
    );
    let node_a_samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(node_a_samples.len(), 1);
    assert_eq!(node_a_samples[0].minute, rfc3339_minute(minute0));
    let node_b_samples = usage.repository_samples_for_node(xp_test_fixtures::label_node2());
    assert_eq!(node_b_samples.len(), 1);
    assert_eq!(
        node_b_samples[0].minute,
        rfc3339_minute(minute0 - Duration::minutes(1))
    );
    usage
        .sampled_minutes_by_node
        .insert(xp_test_fixtures::label_n1().to_owned(), vec![1u8]);
    let node_a_samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(node_a_samples.len(), 1);
    assert_eq!(node_a_samples[0].minute, rfc3339_minute(minute0));
    usage.memberships.clear();
    usage.sampled_minutes_by_node.clear();
    usage
        .sampled_minutes_by_node
        .insert(xp_test_fixtures::label_node2().to_owned(), global);
    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_n1())
            .is_empty()
    );
}

#[test]
fn sampled_empty_minutes_update_existing_per_node_entries_after_membership_clear() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );
    usage.clear_membership("u1::e1");
    usage.record_minute_samples(minute1, false, &[], &resolver, true);
    let samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[1].minute, rfc3339_minute(minute1));
    assert_eq!(samples[1].count, 0);
}

#[test]
fn full_window_shift_clears_per_node_sampled_bitmaps() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let later = minute0 + Duration::minutes(MINUTES_WINDOW as i64);
    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );
    usage.record_minute_samples(
        later,
        false,
        &[sample_node_b("203.0.113.8")],
        &resolver,
        true,
    );
    assert!(
        usage
            .repository_samples_for_node(xp_test_fixtures::label_n1())
            .is_empty()
    );
    let node_b_samples = usage.repository_samples_for_node(xp_test_fixtures::label_node2());
    assert_eq!(node_b_samples.len(), 1);
    assert_eq!(node_b_samples[0].minute, rfc3339_minute(later));
    assert_eq!(node_b_samples[0].count, 1);
}

#[test]
fn repository_samples_do_not_emit_zeroes_for_unsampled_gaps() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let minute8 = minute0 + Duration::minutes(8);
    usage.record_minute_samples(
        minute0,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );
    usage.record_minute_samples(minute1, false, &[], &resolver, true);
    usage.record_minute_samples(
        minute8,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.8"])],
        &resolver,
        true,
    );
    let samples = usage.repository_samples_for_node(xp_test_fixtures::label_n1());
    assert_eq!(samples.len(), 3);
    assert_eq!(samples[0].minute, rfc3339_minute(minute0));
    assert_eq!(samples[1].minute, rfc3339_minute(minute1));
    assert_eq!(samples[2].minute, rfc3339_minute(minute8));
    assert_eq!(samples[2].count, 1);
}

#[test]
fn normalize_recomputes_minutes_and_prunes_memberships() {
    let mut usage = PersistedInboundIpUsage {
        latest_minute: Some("2026-03-08T10:11:00Z".to_string()),
        memberships: BTreeMap::from([(
            "u1::e1".to_string(),
            PersistedInboundIpMembership {
                user_id: "u1".to_string(),
                node_id: xp_test_fixtures::label_n1().to_owned(),
                endpoint_id: xp_test_fixtures::label_endpoint2().to_owned(),
                endpoint_tag: xp_test_fixtures::label_endpoint2().to_owned(),
                ips: BTreeMap::from([(
                    "203.0.113.7".to_string(),
                    PersistedInboundIpRecord {
                        bitmap: {
                            let mut bitmap = zero_bitmap();
                            set_bit(&mut bitmap, MINUTES_WINDOW - 1, true);
                            bitmap
                        },
                        minutes: 99,
                        first_seen_at: xp_test_fixtures::timestamp_at20260308_t101100_z()
                            .to_owned(),
                        last_seen_at: xp_test_fixtures::timestamp_at20240101_t082100_z().to_owned(),
                        geo: PersistedInboundIpGeo::default(),
                    },
                )]),
            },
        )]),
        ..PersistedInboundIpUsage::default()
    };

    let changed = usage.normalize(&BTreeSet::from(["u1::e1".to_string()]));
    assert!(changed);
    assert_eq!(usage.memberships["u1::e1"].ips["203.0.113.7"].minutes, 1);

    let changed = usage.normalize(&BTreeSet::new());
    assert!(changed);
    assert!(usage.memberships.is_empty());
}

#[test]
fn build_window_view_deduplicates_unique_ip_counts_and_merges_segments() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let minute2 = minute1 + Duration::minutes(1);

    usage.record_minute_samples(
        minute0,
        false,
        &[
            sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"]),
            sample("u2::e2", "u2", "n1", "e2", "ep-2", &["203.0.113.7"]),
        ],
        &resolver,
        true,
    );
    usage.record_minute_samples(
        minute1,
        false,
        &[
            sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"]),
            sample("u2::e2", "u2", "n1", "e2", "ep-2", &["198.51.100.9"]),
        ],
        &resolver,
        true,
    );
    usage.record_minute_samples(
        minute2,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );

    let view = build_window_view(
        &usage,
        minute2,
        InboundIpUsageWindow::Hours24,
        &[
            InboundIpUsageMembershipView {
                membership_key: "u1::e1".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint2().to_owned(),
                endpoint_tag: xp_test_fixtures::label_endpoint2().to_owned(),
            },
            InboundIpUsageMembershipView {
                membership_key: "u2::e2".to_string(),
                endpoint_id: xp_test_fixtures::label_endpoint3().to_owned(),
                endpoint_tag: xp_test_fixtures::label_endpoint3().to_owned(),
            },
        ],
        Vec::new(),
    );

    let tail = &view.unique_ip_series[view.unique_ip_series.len() - 3..];
    assert_eq!(tail[0].count, 1);
    assert_eq!(tail[1].count, 2);
    assert_eq!(tail[2].count, 1);

    let ip = view
        .ips
        .iter()
        .find(|item| item.ip == "203.0.113.7")
        .unwrap();
    assert_eq!(ip.minutes, 3);
    assert_eq!(
        ip.endpoint_tags,
        vec![
            xp_test_fixtures::label_endpoint2().to_owned(),
            xp_test_fixtures::label_endpoint3().to_owned(),
        ]
    );

    let lane = view
        .timeline
        .iter()
        .find(|lane| lane.lane_key == "endpoint_2|203.0.113.7")
        .unwrap();
    assert_eq!(lane.minutes, 3);
    assert_eq!(lane.segments.len(), 1);
    assert_eq!(lane.segments[0].start_minute, "2026-03-08T10:11:00+00:00");
    assert_eq!(lane.segments[0].end_minute, "2026-03-08T10:13:00+00:00");
}

#[test]
fn unavailable_minute_keeps_the_last_sampled_watermark() {
    let mut usage = PersistedInboundIpUsage::default();
    let resolver = TestGeoLookup;
    let minute0 = chrono::DateTime::parse_from_rfc3339("2026-03-08T10:11:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let minute1 = minute0 + Duration::minutes(1);
    let minute2 = minute1 + Duration::minutes(1);

    usage.record_minute_samples(minute0, false, &[], &resolver, true);
    assert_eq!(usage.latest_minute_dt(), Some(minute0));

    usage.record_minute_samples(minute1, true, &[], &resolver, true);
    assert_eq!(usage.latest_minute_dt(), Some(minute0));
    assert!(usage.online_stats_unavailable);

    usage.record_minute_samples(
        minute2,
        false,
        &[sample("u1::e1", "u1", "n1", "e1", "ep-1", &["203.0.113.7"])],
        &resolver,
        true,
    );
    assert_eq!(usage.latest_minute_dt(), Some(minute2));
    assert!(!usage.online_stats_unavailable);
    let record = &usage.memberships["u1::e1"].ips["203.0.113.7"];
    assert!(get_bit(&record.bitmap, MINUTES_WINDOW - 1));
    assert!(!get_bit(&record.bitmap, MINUTES_WINDOW - 2));
}
