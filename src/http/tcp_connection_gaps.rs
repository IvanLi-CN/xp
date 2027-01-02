use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};

use crate::tcp_connection_history::{PointSeries, Resolution, floor_bucket, floor_minute};

use super::tcp_connections::GapView;
use crate::tcp_connection_history::Point;

pub(super) fn coverage_expected(
    point: &Point,
    resolution: Option<Resolution>,
    now: DateTime<Utc>,
) -> u32 {
    let Some(resolution) = resolution else {
        return point.samples_expected;
    };
    let bucket_start = floor_bucket(point.bucket_start, resolution);
    let bucket_end = bucket_start + Duration::minutes(resolution.minutes());
    if now >= bucket_end {
        return point.samples_expected;
    }
    if now <= bucket_start {
        return 0;
    }
    let elapsed = (now - bucket_start).num_minutes();
    u32::try_from(elapsed.clamp(0, i64::from(point.samples_expected)))
        .unwrap_or(point.samples_expected)
}

pub(super) fn trailing_incomplete(
    series: &PointSeries,
    resolution: Option<Resolution>,
    now: DateTime<Utc>,
) -> bool {
    let Some(last) = series.total.last() else {
        return true;
    };
    let last_complete = match resolution {
        None => now - Duration::minutes(1),
        Some(resolution) => {
            let bucket = floor_bucket(now, resolution);
            if bucket + Duration::minutes(resolution.minutes()) <= now {
                bucket
            } else {
                bucket - Duration::minutes(resolution.minutes())
            }
        }
    };
    match resolution {
        None => floor_minute(last.bucket_start) < last_complete,
        Some(resolution) => floor_bucket(last.bucket_start, resolution) < last_complete,
    }
}

pub(super) fn current_bucket_incomplete(
    series: &PointSeries,
    resolution: Option<Resolution>,
    now: DateTime<Utc>,
) -> bool {
    let Some(resolution) = resolution else {
        return false;
    };
    let current = floor_bucket(now, resolution);
    if now <= current {
        return false;
    }
    series
        .total
        .last()
        .is_none_or(|last| floor_bucket(last.bucket_start, resolution) < current)
}

/// Gaps are only derived between observed buckets. Eviction, pre-history windows, the active
/// incomplete bucket and trailing staleness are expressed through coverage/quality instead of
/// fabricated capture failures.
pub(super) fn local_gaps(series: &PointSeries, resolution: Option<Resolution>) -> Vec<GapView> {
    let (Some(first), Some(last)) = (series.total.first(), series.total.last()) else {
        return Vec::new();
    };
    let step_minutes = resolution.map_or(1, Resolution::minutes);
    let mut cursor = match resolution {
        None => floor_minute(first.bucket_start),
        Some(resolution) => floor_bucket(first.bucket_start, resolution),
    };
    let last_bucket = match resolution {
        None => floor_minute(last.bucket_start),
        Some(resolution) => floor_bucket(last.bucket_start, resolution),
    };
    let existing: BTreeSet<i64> = series
        .total
        .iter()
        .map(|point| point.bucket_start.timestamp())
        .collect();
    let mut gaps = Vec::new();
    let mut gap_start: Option<DateTime<Utc>> = None;
    let mut gap_end: Option<DateTime<Utc>> = None;
    while cursor <= last_bucket {
        if !existing.contains(&cursor.timestamp()) {
            if gap_start.is_none() {
                gap_start = Some(cursor);
            }
            gap_end = Some(cursor + Duration::minutes(step_minutes - 1));
        } else if let Some(start) = gap_start.take() {
            let end = gap_end.take().unwrap_or(start);
            gaps.push(gap_view(start, end));
        }
        cursor += Duration::minutes(step_minutes);
    }
    if let Some(start) = gap_start {
        let end = gap_end.unwrap_or(start);
        gaps.push(gap_view(start, end));
    }
    gaps
}

fn gap_view(start: DateTime<Utc>, end: DateTime<Utc>) -> GapView {
    GapView {
        start: start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        end: end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        reason: "capture_failed".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::*;
    use crate::tcp_connection_history::Point;

    fn point(bucket_start: DateTime<Utc>, expected: u32, actual: u32) -> Point {
        Point {
            bucket_start,
            min: 0,
            avg: 0.0,
            max: 0,
            samples_expected: expected,
            samples_actual: actual,
            truncated: false,
            partial: false,
        }
    }

    fn window_points(
        now: DateTime<Utc>,
        resolution: Resolution,
        current_actual: u32,
    ) -> Vec<Point> {
        let expected_start = now - Duration::hours(24) + Duration::minutes(1);
        let step = Duration::minutes(resolution.minutes());
        let expected = resolution.minutes() as u32;
        let current = floor_bucket(now, resolution);
        let mut cursor = floor_bucket(expected_start, resolution);
        let mut points = Vec::new();
        while cursor < current {
            points.push(point(cursor, expected, expected));
            cursor += step;
        }
        points.push(point(current, expected, current_actual));
        points
    }

    fn raw_window_points(now: DateTime<Utc>) -> Vec<Point> {
        let mut cursor = now - Duration::hours(24) + Duration::minutes(1);
        let mut points = Vec::new();
        while cursor < now {
            points.push(point(cursor, 1, 1));
            cursor += Duration::minutes(1);
        }
        points
    }

    #[test]
    fn raw_series_reports_missing_minutes_between_observed_points() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let series = PointSeries {
            total: vec![
                point(base, 1, 1),
                point(base + Duration::minutes(1), 1, 1),
                point(base + Duration::minutes(4), 1, 1),
            ],
            ..PointSeries::default()
        };
        let gaps = local_gaps(&series, None);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, "2026-01-01T00:02:00Z");
        assert_eq!(gaps[0].end, "2026-01-01T00:03:00Z");
        assert_eq!(gaps[0].reason, "capture_failed");
    }

    #[test]
    fn raw_series_skips_leading_and_trailing_missing_minutes() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let series = PointSeries {
            total: vec![
                point(base + Duration::minutes(2), 1, 1),
                point(base + Duration::minutes(4), 1, 1),
            ],
            ..PointSeries::default()
        };
        let gaps = local_gaps(&series, None);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, "2026-01-01T00:03:00Z");
        assert_eq!(gaps[0].end, "2026-01-01T00:03:00Z");
    }

    #[test]
    fn rollup_series_reports_missing_buckets_between_observed_buckets() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let series = PointSeries {
            total: vec![point(base, 5, 5), point(base + Duration::minutes(10), 5, 5)],
            ..PointSeries::default()
        };
        let gaps = local_gaps(&series, Some(Resolution::FiveMinute));
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, "2026-01-01T00:05:00Z");
        assert_eq!(gaps[0].end, "2026-01-01T00:09:00Z");
    }

    #[test]
    fn rollup_series_does_not_report_the_current_incomplete_bucket() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let series = PointSeries {
            total: vec![point(base, 5, 1)],
            ..PointSeries::default()
        };
        let gaps = local_gaps(&series, Some(Resolution::FiveMinute));
        assert!(gaps.is_empty());
    }

    #[test]
    fn partial_bucket_coverage_marks_quality_partial() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let now = base + Duration::minutes(10);
        let mut points = window_points(now, Resolution::FiveMinute, 0);
        points[0].samples_actual = 3;
        let series = PointSeries {
            total: points,
            ..PointSeries::default()
        };
        let deleted = crate::state::DeletedEndpointRegistry::default();
        let snapshot = crate::http::tcp_connections::build_history_snapshot(
            crate::http::tcp_connections::HistoryRequest {
                series: &series,
                window: crate::http::tcp_connections::HistoryWindow::Hours24,
                resolution: Some(Resolution::FiveMinute),
                deleted: &deleted,
                node_id: xp_test_fixtures::identifier_ulid_d(),
                endpoint_filter: &[],
                subjects_limit: 20,
                reasons: Vec::new(),
                gaps: Vec::new(),
                now,
            },
        );
        assert_eq!(snapshot.quality, "partial");
    }

    #[test]
    fn current_incomplete_bucket_does_not_mark_quality_partial() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let now = base + Duration::minutes(2);
        let series = PointSeries {
            total: window_points(now, Resolution::FiveMinute, 2),
            ..PointSeries::default()
        };
        let deleted = crate::state::DeletedEndpointRegistry::default();
        let snapshot = crate::http::tcp_connections::build_history_snapshot(
            crate::http::tcp_connections::HistoryRequest {
                series: &series,
                window: crate::http::tcp_connections::HistoryWindow::Hours24,
                resolution: Some(Resolution::FiveMinute),
                deleted: &deleted,
                node_id: xp_test_fixtures::identifier_ulid_d(),
                endpoint_filter: &[],
                subjects_limit: 20,
                reasons: Vec::new(),
                gaps: Vec::new(),
                now,
            },
        );
        assert_eq!(snapshot.quality, "complete");
    }

    #[test]
    fn non_empty_gaps_mark_quality_partial_with_full_coverage() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let now = base + Duration::minutes(5);
        let series = PointSeries {
            total: raw_window_points(now),
            ..PointSeries::default()
        };
        let deleted = crate::state::DeletedEndpointRegistry::default();
        let snapshot = crate::http::tcp_connections::build_history_snapshot(
            crate::http::tcp_connections::HistoryRequest {
                series: &series,
                window: crate::http::tcp_connections::HistoryWindow::Hours24,
                resolution: None,
                deleted: &deleted,
                node_id: xp_test_fixtures::identifier_ulid_d(),
                endpoint_filter: &[],
                subjects_limit: 20,
                reasons: Vec::new(),
                gaps: vec![GapView {
                    start: "2026-01-01T00:01:00Z".to_string(),
                    end: "2026-01-01T00:01:00Z".to_string(),
                    reason: "capture_failed".to_string(),
                }],
                now,
            },
        );
        assert_eq!(snapshot.quality, "partial");
    }

    #[test]
    fn missing_current_bucket_marks_quality_partial() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let now = base + Duration::minutes(4);
        let mut points = window_points(now, Resolution::FiveMinute, 2);
        points.pop();
        let series = PointSeries {
            total: points,
            ..PointSeries::default()
        };
        let deleted = crate::state::DeletedEndpointRegistry::default();
        let snapshot = crate::http::tcp_connections::build_history_snapshot(
            crate::http::tcp_connections::HistoryRequest {
                series: &series,
                window: crate::http::tcp_connections::HistoryWindow::Hours24,
                resolution: Some(Resolution::FiveMinute),
                deleted: &deleted,
                node_id: xp_test_fixtures::identifier_ulid_d(),
                endpoint_filter: &[],
                subjects_limit: 20,
                reasons: Vec::new(),
                gaps: Vec::new(),
                now,
            },
        );
        assert_eq!(snapshot.quality, "partial");
    }

    #[test]
    fn leading_missing_coverage_marks_quality_partial_without_gaps() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let now = base + Duration::minutes(5);
        let series = PointSeries {
            total: vec![point(now - Duration::minutes(1), 1, 1)],
            ..PointSeries::default()
        };
        let deleted = crate::state::DeletedEndpointRegistry::default();
        let snapshot = crate::http::tcp_connections::build_history_snapshot(
            crate::http::tcp_connections::HistoryRequest {
                series: &series,
                window: crate::http::tcp_connections::HistoryWindow::Hours24,
                resolution: None,
                deleted: &deleted,
                node_id: xp_test_fixtures::identifier_ulid_d(),
                endpoint_filter: &[],
                subjects_limit: 20,
                reasons: Vec::new(),
                gaps: Vec::new(),
                now,
            },
        );
        assert_eq!(snapshot.quality, "partial");
    }

    #[test]
    fn trailing_staleness_marks_quality_partial_without_gaps() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let now = base + Duration::minutes(5);
        let mut points = raw_window_points(now);
        points.truncate(points.len() - 2);
        let series = PointSeries {
            total: points,
            ..PointSeries::default()
        };
        let deleted = crate::state::DeletedEndpointRegistry::default();
        let snapshot = crate::http::tcp_connections::build_history_snapshot(
            crate::http::tcp_connections::HistoryRequest {
                series: &series,
                window: crate::http::tcp_connections::HistoryWindow::Hours24,
                resolution: None,
                deleted: &deleted,
                node_id: xp_test_fixtures::identifier_ulid_d(),
                endpoint_filter: &[],
                subjects_limit: 20,
                reasons: Vec::new(),
                gaps: Vec::new(),
                now,
            },
        );
        assert_eq!(snapshot.quality, "partial");
    }
}
