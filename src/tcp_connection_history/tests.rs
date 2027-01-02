use super::*;
use crate::tcp_connection_history::test_support::deleted_registry;
use crate::tcp_connection_history::test_support::legacy_usage;

#[test]
fn imports_legacy_minutes_once_and_never_overwrites_full_class_data() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TcpConnectionHistoryStore::open(dir.path()).unwrap();
    let minute = floor_minute(Utc::now());
    let usage = legacy_usage(minute);
    let node = xp_test_fixtures::label_node1_variant2();
    let endpoint = xp_test_fixtures::endpoint_fixtureinline_a();

    assert!(store.import_legacy(node, &usage).unwrap());
    let minutes = store.load_minutes(node, minute, minute).unwrap();
    assert_eq!(minutes.len(), 1);
    assert_eq!(minutes[0].total, 3);
    assert!(minutes[0].partial);
    assert_eq!(
        minutes[0].counts[&(ConnectionClass::Inbound, endpoint.to_string())],
        3
    );
    let bucket = floor_bucket(minute, Resolution::FiveMinute);
    let rollup = store
        .load_rollup_series(node, Resolution::FiveMinute, bucket, bucket)
        .unwrap();
    assert_eq!(rollup.total.len(), 1);
    assert!(rollup.legacy_inbound_only);
    assert!(rollup.total[0].partial);

    let full = FullSiteMinuteSample::new(
        BTreeMap::from([((ConnectionClass::Inbound, endpoint.to_string()), 5_u32)]),
        false,
        false,
        vec![ConnectionClass::Inbound],
    );
    store.record_minute(node, minute, &full).unwrap();
    assert!(!store.import_legacy(node, &usage).unwrap());
    let minutes = store.load_minutes(node, minute, minute).unwrap();
    assert_eq!(minutes[0].total, 5);
    assert!(!minutes[0].partial);
}

#[test]
fn rollups_persist_total_and_class_points_without_summing_subject_maxima() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TcpConnectionHistoryStore::open(dir.path()).unwrap();
    let minute = floor_bucket(floor_minute(Utc::now()), Resolution::FiveMinute);
    let node = xp_test_fixtures::label_node1_variant2();
    let endpoint = xp_test_fixtures::endpoint_fixtureinline_a();
    let first = FullSiteMinuteSample::new(
        BTreeMap::from([
            ((ConnectionClass::Inbound, endpoint.to_string()), 4_u32),
            ((ConnectionClass::OutboundOther, "0".to_string()), 1_u32),
        ]),
        false,
        false,
        vec![ConnectionClass::Inbound, ConnectionClass::OutboundOther],
    );
    store.record_minute(node, minute, &first).unwrap();
    let second = FullSiteMinuteSample::new(
        BTreeMap::from([((ConnectionClass::Inbound, endpoint.to_string()), 0_u32)]),
        false,
        false,
        vec![ConnectionClass::Inbound],
    );
    store
        .record_minute(node, minute + Duration::minutes(1), &second)
        .unwrap();
    store
        .refresh_rollups_for_minute(node, minute + Duration::minutes(1))
        .unwrap();
    store.refresh_rollups_for_minute(node, minute).unwrap();

    let start = floor_bucket(minute, Resolution::FiveMinute);
    let series = store
        .load_rollup_series(node, Resolution::FiveMinute, start, start)
        .unwrap();
    assert_eq!(series.total.len(), 1);
    assert_eq!(series.total[0].max, 5);
    assert_eq!(series.total[0].samples_actual, 2);
    assert_eq!(series.classes[&ConnectionClass::Inbound][0].max, 4);
    let daily = store
        .load_rollup_series(
            node,
            Resolution::Daily,
            floor_bucket(minute, Resolution::Daily),
            floor_bucket(minute, Resolution::Daily),
        )
        .unwrap();
    assert_eq!(daily.total.len(), 1);
    assert!(daily.total[0].samples_expected >= 1);
}

#[test]
fn deleted_endpoint_subjects_are_removed_without_touching_total() {
    let mut series = PointSeries::default();
    let start = DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    series.total.push(Point {
        bucket_start: start,
        min: 2,
        avg: 2.0,
        max: 2,
        samples_expected: 1,
        samples_actual: 1,
        truncated: false,
        partial: false,
    });
    series.subjects.insert(
        (
            ConnectionClass::Inbound,
            xp_test_fixtures::endpoint_fixtureinline_a().to_string(),
        ),
        Vec::new(),
    );
    series.subjects.insert(
        (
            ConnectionClass::Inbound,
            xp_test_fixtures::endpoint_fixtureinline_b().to_string(),
        ),
        Vec::new(),
    );
    let registry = deleted_registry();
    let deleted = deleted_subjects(&registry, xp_test_fixtures::label_node1_variant2());
    filter_deleted_subjects(&mut series, &deleted);
    assert!(!series.subjects.contains_key(&(
        ConnectionClass::Inbound,
        xp_test_fixtures::endpoint_fixtureinline_a().to_string()
    )));
    assert!(series.subjects.contains_key(&(
        ConnectionClass::Inbound,
        xp_test_fixtures::endpoint_fixtureinline_b().to_string()
    )));
    assert_eq!(series.total[0].max, 2);
}

#[test]
fn registry_filter_is_scoped_to_the_node() {
    let registry = deleted_registry();
    let deleted = deleted_subjects(&registry, xp_test_fixtures::label_node1_variant2());
    assert_eq!(
        deleted[&ConnectionClass::Inbound],
        vec![xp_test_fixtures::endpoint_fixtureinline_a().to_string()]
    );
}

#[test]
fn tcp_port_map_ignores_udp_only_hysteria2_endpoints() {
    let vless = Endpoint {
        endpoint_id: xp_test_fixtures::endpoint_fixtureinline_a().to_string(),
        node_id: xp_test_fixtures::label_node1_variant2().to_string(),
        tag: xp_test_fixtures::endpoint_tag_fixture28().to_string(),
        kind: EndpointKind::VlessRealityVisionTcp,
        port: 58444,
        meta: serde_json::json!({}),
    };
    let hysteria2 = Endpoint {
        endpoint_id: xp_test_fixtures::endpoint_fixtureinline_b().to_string(),
        node_id: xp_test_fixtures::label_node1_variant2().to_string(),
        tag: xp_test_fixtures::endpoint_tag_fixture41().to_string(),
        kind: EndpointKind::Hysteria2,
        port: 58444,
        meta: serde_json::json!({}),
    };

    let shared = tcp_listen_ports(&[vless.clone(), hysteria2.clone()]);
    assert_eq!(shared.get(&58444), Some(&vless.endpoint_id));
    assert_eq!(shared.len(), 1);
    assert!(tcp_listen_ports(&[hysteria2]).is_empty());
}

#[test]
fn local_buffer_status_reports_capacity_entries_and_drop_stats() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TcpConnectionHistoryStore::open(dir.path()).unwrap();
    let minute = floor_minute(Utc::now());
    let node = xp_test_fixtures::label_node1_variant2();
    let sample = FullSiteMinuteSample::new(
        BTreeMap::from([(
            (
                ConnectionClass::Inbound,
                xp_test_fixtures::endpoint_fixtureinline_a().to_string(),
            ),
            3_u32,
        )]),
        false,
        false,
        vec![ConnectionClass::Inbound],
    );
    for offset in 0..200 {
        store
            .record_minute(node, minute + Duration::minutes(offset), &sample)
            .unwrap();
    }
    let before = history_buffer::current_unix_seconds();
    let entries_before = store.buffer_entries;
    let max_entries = 0;
    let mut entries = store.buffer_entries;
    let mut stats = store.buffer_stats;
    enforce_buffer_cap_with_limits(
        &mut store.conn,
        dir.path(),
        max_entries,
        u64::MAX,
        &mut entries,
        &mut stats,
    )
    .unwrap();
    store.buffer_entries = entries;
    store.buffer_stats = stats;
    store.refresh_buffer_cache();
    let status = store.buffer_status().unwrap();
    assert_eq!(status.store, TCP_STORE);
    assert_eq!(status.entries, max_entries);
    let headers: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM minute_header", [], |row| row.get(0))
        .unwrap();
    assert_eq!(headers, 0);
    assert!(status.bytes > 0);
    assert_eq!(status.capacity_entries, TCP_MAX_ENTRIES);
    assert_eq!(status.capacity_bytes, TCP_MAX_BYTES);
    assert_eq!(status.retention_seconds, TCP_RETENTION_SECONDS);
    assert_eq!(status.dropped_oldest_total, entries_before);
    assert!(
        status.dropped_oldest_bytes_total > 0,
        "dropped bytes={}",
        status.dropped_oldest_bytes_total
    );
    assert!(status.last_drop_timestamp_seconds.unwrap() >= before);
}
