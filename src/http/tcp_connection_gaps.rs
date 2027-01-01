use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};

use crate::tcp_connection_history::{PointSeries, Resolution};

use super::tcp_connections::GapView;

pub(super) fn local_gaps(
    series: &PointSeries,
    resolution: Option<Resolution>,
    expected_start: DateTime<Utc>,
    expected_end: DateTime<Utc>,
) -> Vec<GapView> {
    if series.total.is_empty() {
        return Vec::new();
    }
    let (step_minutes, mut cursor, last_bucket) = match resolution {
        None => (1_i64, expected_start, expected_end),
        Some(resolution) => (
            resolution.minutes(),
            crate::tcp_connection_history::floor_bucket(expected_start, resolution),
            crate::tcp_connection_history::floor_bucket(expected_end, resolution),
        ),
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
        let gaps = local_gaps(&series, None, base, base + Duration::minutes(4));
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, "2026-01-01T00:02:00Z");
        assert_eq!(gaps[0].end, "2026-01-01T00:03:00Z");
        assert_eq!(gaps[0].reason, "capture_failed");
    }

    #[test]
    fn rollup_series_reports_missing_buckets_between_observed_buckets() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let series = PointSeries {
            total: vec![point(base, 5, 5), point(base + Duration::minutes(10), 5, 5)],
            ..PointSeries::default()
        };
        let gaps = local_gaps(
            &series,
            Some(Resolution::FiveMinute),
            base,
            base + Duration::minutes(10),
        );
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, "2026-01-01T00:05:00Z");
        assert_eq!(gaps[0].end, "2026-01-01T00:09:00Z");
    }

    #[test]
    fn partial_bucket_coverage_marks_quality_partial() {
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let series = PointSeries {
            total: vec![point(base, 5, 3)],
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
            },
        );
        assert_eq!(snapshot.quality, "partial");
    }
}
