use super::*;

#[test]
fn merged_reports_align_by_timestamp_and_preserve_missing_node_values() {
    let first = report_with_current_points(
        "2026-05-20T00:10:00Z",
        vec![
            traffic_point(
                "2026-05-20T00:00:00Z".to_string(),
                "2026-05-20T00:05:00Z".to_string(),
                Some(100),
                Some(1),
                true,
                false,
            ),
            traffic_point(
                "2026-05-20T00:05:00Z".to_string(),
                "2026-05-20T00:10:00Z".to_string(),
                Some(10),
                Some(1),
                true,
                false,
            ),
        ],
    );
    let second = report_with_current_points(
        "2026-05-20T00:15:00Z",
        vec![
            traffic_point(
                "2026-05-20T00:05:00Z".to_string(),
                "2026-05-20T00:10:00Z".to_string(),
                Some(20),
                Some(2),
                true,
                false,
            ),
            traffic_point(
                "2026-05-20T00:10:00Z".to_string(),
                "2026-05-20T00:15:00Z".to_string(),
                Some(30),
                Some(3),
                true,
                false,
            ),
        ],
    );

    let merged = merge_traffic_reports(
        &[first, second],
        TrafficWindow::Hours24,
        "2026-05-20T00:15:00Z".parse().unwrap(),
    );
    let at_five = merged
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:05:00Z")
        .unwrap();
    let at_ten = merged
        .current
        .iter()
        .find(|point| point.start_at == "2026-05-20T00:10:00Z")
        .unwrap();
    assert_eq!(at_five.uplink_bytes, Some(30));
    assert_eq!(at_ten.uplink_bytes, None);
    assert!(merged.partial);
}

#[test]
fn merged_reports_sum_lower_bound_points_instead_of_null() {
    let window_end: DateTime<Utc> = "2026-05-20T00:10:00Z".parse().unwrap();
    let start = window_end - ChronoDuration::hours(24);
    let points = |lower: Option<usize>| {
        (0..288)
            .map(|index| {
                let bucket_start = start + ChronoDuration::minutes(5 * index as i64);
                let value = if lower == Some(index) { 0 } else { 100 };
                traffic_point(
                    rfc3339(bucket_start),
                    rfc3339(bucket_start + ChronoDuration::minutes(5)),
                    Some(value),
                    Some(value),
                    lower != Some(index),
                    false,
                )
            })
            .collect::<Vec<_>>()
    };
    let lower = report_with_current_points("2026-05-20T00:10:00Z", points(Some(0)));
    let counted = report_with_current_points("2026-05-20T00:10:00Z", points(None));

    let merged = merge_traffic_reports(
        &[lower, counted],
        TrafficWindow::Hours24,
        "2026-05-20T00:10:00Z".parse().unwrap(),
    );
    let bucket = merged
        .current
        .iter()
        .find(|point| point.start_at == rfc3339(start))
        .unwrap();
    assert_eq!(bucket.uplink_bytes, Some(100));
    assert_eq!(bucket.downlink_bytes, Some(100));
    assert_eq!(bucket.total_bytes, Some(200));
    assert!(!bucket.complete);
    assert!(merged.partial);
    // A lower bound is incomplete, not a gap: the gap warning must not fire.
    assert!(
        !merged
            .warnings
            .iter()
            .any(|warning| warning.contains("sampling gap"))
    );
}

#[test]
fn merged_reports_do_not_sum_incompatible_quota_cycles() {
    let mut first = report_with_current_points("2026-05-20T00:10:00Z", Vec::new());
    first.summary.mode = "cycle".to_string();
    first.summary.cycle_start_at =
        Some(xp_test_fixtures::timestamp_at20260501_t000000_z().to_owned());
    first.summary.cycle_end_at =
        Some(xp_test_fixtures::timestamp_at20260601_t000000_z().to_owned());
    first.summary.uplink_bytes = xp_test_fixtures::number_value100();
    first.summary.downlink_bytes = xp_test_fixtures::number_value200();
    first.summary.total_bytes = xp_test_fixtures::number_value300();

    let mut second = report_with_current_points("2026-05-20T00:10:00Z", Vec::new());
    second.summary.mode = "cycle".to_string();
    second.summary.cycle_start_at =
        Some(xp_test_fixtures::timestamp_at20260515_t000000_z().to_owned());
    second.summary.cycle_end_at =
        Some(xp_test_fixtures::timestamp_at20260615_t000000_z().to_owned());
    second.summary.uplink_bytes = xp_test_fixtures::number_value40();
    second.summary.downlink_bytes = xp_test_fixtures::number_value50();
    second.summary.total_bytes = xp_test_fixtures::number_value900();

    let merged = merge_traffic_reports(
        &[first, second],
        TrafficWindow::Hours24,
        "2026-05-20T00:10:00Z".parse().unwrap(),
    );

    assert_eq!(merged.summary.uplink_bytes, 0);
    assert_eq!(merged.summary.downlink_bytes, 0);
    assert_eq!(merged.summary.total_bytes, 0);
    assert!(!merged.summary.complete);
    assert!(merged.summary.cycle_start_at.is_none());
    assert!(
        merged
            .warnings
            .iter()
            .any(|warning| warning == "traffic summaries span different quota cycles")
    );
}
