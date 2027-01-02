//! Compact (`series=compact`) columnar projection of the TCP connection history view.
//!
//! The projection is derived from the same [`HistorySnapshot`] the legacy view is built from, so
//! every bucket value keeps a single source of truth: the legacy response is unchanged byte for
//! byte while this shape only re-encodes the same points.

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;

use crate::tcp_connection_history::Point;
use crate::tcp_connection_usage::TcpConnectionUsageEndpointSeries;

use super::tcp_connections::{
    DeletedSubject, GapView, HistorySnapshot, SnapshotSeries, SnapshotSubject,
};

pub(super) const SERIES_ENCODING_COMPACT: &str = "compact";
pub(super) const COMPACT_CAPABILITY: &str = "admin.node-tcp-connections-compact-v1";

/// Bucket step of the projection, derived from the already-resolved resolution.
pub(super) fn step_seconds(resolution: &str) -> u32 {
    match resolution {
        "5m" => 300,
        "daily" => 86_400,
        _ => 60,
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub(super) struct SeriesGrid {
    pub(super) step_seconds: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(super) enum CompactExpected {
    Uniform(u32),
    PerBucket(Vec<u32>),
}

#[derive(Debug, Clone, Serialize, Default)]
pub(super) struct CompactColumns {
    pub(super) at: Vec<u32>,
    pub(super) max: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) min: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) avg: Option<Vec<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) actual: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expected: Option<CompactExpected>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CompactSeries {
    pub(super) approximate: bool,
    #[serde(flatten)]
    pub(super) columns: CompactColumns,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CompactClassSeries {
    pub(super) class: String,
    pub(super) approximate: bool,
    #[serde(flatten)]
    pub(super) columns: CompactColumns,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CompactSubjectSeries {
    pub(super) class: String,
    pub(super) subject: String,
    pub(super) approximate: bool,
    #[serde(flatten)]
    pub(super) columns: CompactColumns,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CompactPartialBucket {
    pub(super) index: u32,
    pub(super) reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CompactHistoryView {
    pub(super) window: String,
    pub(super) window_start: String,
    pub(super) window_end: String,
    pub(super) resolution: String,
    pub(super) quality: String,
    pub(super) reasons: Vec<String>,
    pub(super) truncated: bool,
    pub(super) truncated_buckets: Vec<u32>,
    pub(super) partial_buckets: Vec<CompactPartialBucket>,
    pub(super) deleted_subjects: Vec<DeletedSubject>,
    pub(super) subjects_truncated: bool,
    pub(super) subjects_omitted: bool,
    pub(super) subjects_next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) watermark: Option<String>,
    pub(super) gaps: Vec<GapView>,
    pub(super) series_encoding: &'static str,
    pub(super) series_grid: SeriesGrid,
    pub(super) total: CompactSeries,
    pub(super) classes: Vec<CompactClassSeries>,
    pub(super) subjects: Vec<CompactSubjectSeries>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CompactEndpointSeries {
    pub(super) endpoint_id: String,
    pub(super) endpoint_tag: String,
    pub(super) port: u16,
    pub(super) start: u32,
    pub(super) count: Vec<u32>,
}

fn bucket_index(at: DateTime<Utc>, origin: DateTime<Utc>, step: i64) -> Option<u32> {
    let seconds = at.signed_duration_since(origin).num_seconds();
    if seconds < 0 {
        return None;
    }
    u32::try_from(seconds / step).ok()
}

fn compact_columns(points: &[Point], origin: DateTime<Utc>, step: i64) -> CompactColumns {
    let detailed = step != 60;
    let mut columns = CompactColumns {
        at: Vec::with_capacity(points.len()),
        max: Vec::with_capacity(points.len()),
        min: detailed.then(Vec::new),
        avg: detailed.then(Vec::new),
        actual: detailed.then(Vec::new),
        expected: None,
    };
    let mut expected = Vec::with_capacity(points.len());
    for point in points {
        let Some(index) = bucket_index(point.bucket_start, origin, step) else {
            continue;
        };
        columns.at.push(index);
        columns.max.push(point.max);
        if detailed {
            columns.min.as_mut().expect("initialized").push(point.min);
            columns.avg.as_mut().expect("initialized").push(point.avg);
            columns
                .actual
                .as_mut()
                .expect("initialized")
                .push(point.samples_actual);
            expected.push(point.samples_expected);
        }
    }
    if detailed && !expected.is_empty() {
        let uniform = expected.iter().all(|value| *value == expected[0]);
        columns.expected = Some(if uniform {
            CompactExpected::Uniform(expected[0])
        } else {
            CompactExpected::PerBucket(expected)
        });
    }
    columns
}

/// Re-encodes the snapshot as the compact columnar projection.
pub(super) fn compact_history(snapshot: &HistorySnapshot, step_seconds: u32) -> CompactHistoryView {
    let origin = snapshot.window_start;
    let step = i64::from(step_seconds);
    let truncated_buckets = snapshot
        .total
        .iter()
        .filter(|point| point.truncated)
        .filter_map(|point| bucket_index(point.bucket_start, origin, step))
        .collect::<Vec<_>>();
    let partial_buckets = snapshot
        .total
        .iter()
        .filter(|point| point.partial)
        .filter_map(|point| {
            bucket_index(point.bucket_start, origin, step).map(|index| CompactPartialBucket {
                index,
                reason: if snapshot
                    .reasons
                    .iter()
                    .any(|reason| reason == "legacy_inbound_only")
                {
                    "legacy_inbound_only"
                } else {
                    "partial_read"
                }
                .to_string(),
            })
        })
        .collect::<Vec<_>>();
    CompactHistoryView {
        window: snapshot.window.clone(),
        window_start: snapshot
            .window_start
            .to_rfc3339_opts(SecondsFormat::Secs, true),
        window_end: snapshot
            .window_end
            .to_rfc3339_opts(SecondsFormat::Secs, true),
        resolution: snapshot.resolution.clone(),
        quality: snapshot.quality.clone(),
        reasons: snapshot.reasons.clone(),
        truncated: !truncated_buckets.is_empty(),
        truncated_buckets,
        partial_buckets,
        deleted_subjects: snapshot.deleted_subjects.clone(),
        subjects_truncated: snapshot.subjects_truncated,
        subjects_omitted: snapshot.subjects_omitted,
        subjects_next_cursor: None,
        watermark: snapshot.watermark.clone(),
        gaps: snapshot.gaps.clone(),
        series_encoding: SERIES_ENCODING_COMPACT,
        series_grid: SeriesGrid { step_seconds },
        total: CompactSeries {
            approximate: false,
            columns: compact_columns(&snapshot.total, origin, step),
        },
        classes: snapshot
            .classes
            .iter()
            .map(|series: &SnapshotSeries| CompactClassSeries {
                class: series.class.clone(),
                approximate: series.approximate,
                columns: compact_columns(&series.points, origin, step),
            })
            .collect(),
        subjects: snapshot
            .subjects
            .iter()
            .map(|series: &SnapshotSubject| CompactSubjectSeries {
                class: series.class.clone(),
                subject: series.subject.clone(),
                approximate: false,
                columns: compact_columns(&series.points, origin, step),
            })
            .collect(),
    }
}

/// Folds the legacy per-minute endpoint series onto the shared grid, keeping the bucket maximum.
///
/// A gauge sample cannot be summed; the chart reads the per-bucket peak, which matches the
/// `max` column of the history series. Buckets before `window_start` are clipped.
pub(super) fn compact_endpoint_series(
    series: &[TcpConnectionUsageEndpointSeries],
    origin: DateTime<Utc>,
    window_end: DateTime<Utc>,
    step_seconds: u32,
) -> Vec<CompactEndpointSeries> {
    let step = i64::from(step_seconds);
    let end_index = bucket_index(window_end, origin, step).unwrap_or_default();
    series
        .iter()
        .map(|item| {
            let mut buckets = BTreeMap::<u32, u32>::new();
            for point in &item.series {
                let Ok(minute) = DateTime::parse_from_rfc3339(&point.minute) else {
                    continue;
                };
                let Some(index) = bucket_index(minute.with_timezone(&Utc), origin, step) else {
                    continue;
                };
                if index > end_index {
                    continue;
                }
                buckets
                    .entry(index)
                    .and_modify(|value| *value = (*value).max(point.count))
                    .or_insert(point.count);
            }
            let Some((first, _)) = buckets.iter().next() else {
                return CompactEndpointSeries {
                    endpoint_id: item.endpoint_id.clone(),
                    endpoint_tag: item.endpoint_tag.clone(),
                    port: item.port,
                    start: 0,
                    count: Vec::new(),
                };
            };
            let first = *first;
            let last = *buckets.keys().next_back().expect("non-empty");
            CompactEndpointSeries {
                endpoint_id: item.endpoint_id.clone(),
                endpoint_tag: item.endpoint_tag.clone(),
                port: item.port,
                start: first,
                count: (first..=last)
                    .map(|index| buckets.get(&index).copied().unwrap_or_default())
                    .collect(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::http::tcp_connections::{HistoryRequest, HistoryWindow, legacy_view};
    use crate::state::DeletedEndpointRegistry;
    use crate::tcp_connection_history::{ConnectionClass, PointSeries, Resolution};
    use crate::tcp_connection_usage::TcpConnectionUsageSeriesPoint;

    fn base() -> DateTime<Utc> {
        DateTime::from_timestamp(1_796_000_000, 0).expect("timestamp")
    }

    fn point(bucket_start: DateTime<Utc>, min: u32, avg: f64, max: u32) -> Point {
        Point {
            bucket_start,
            min,
            avg,
            max,
            samples_expected: 5,
            samples_actual: 5,
            truncated: false,
            partial: false,
        }
    }

    fn snapshot(
        series: &PointSeries,
        window: HistoryWindow,
        resolution: Option<Resolution>,
    ) -> HistorySnapshot {
        let deleted = DeletedEndpointRegistry::default();
        crate::http::tcp_connections::build_history_snapshot(HistoryRequest {
            series,
            window,
            resolution,
            deleted: &deleted,
            node_id: xp_test_fixtures::identifier_ulid_d(),
            endpoint_filter: &[],
            subjects_limit: 20,
            reasons: Vec::new(),
            gaps: Vec::new(),
            now: base() + Duration::days(2),
        })
    }

    fn index_of(bucket_start: &str, origin: &str, step: i64) -> u32 {
        let at = DateTime::parse_from_rfc3339(bucket_start)
            .expect("bucket")
            .with_timezone(&Utc);
        let origin = DateTime::parse_from_rfc3339(origin)
            .expect("origin")
            .with_timezone(&Utc);
        u32::try_from(at.signed_duration_since(origin).num_seconds() / step).expect("index")
    }

    fn five_minute_series() -> PointSeries {
        let start = base();
        let mut series = PointSeries::default();
        let mut total = Vec::new();
        for offset in 0..3 {
            let mut item = point(
                start + Duration::minutes(offset * 5),
                2 + offset as u32,
                4.5,
                9 + offset as u32,
            );
            item.truncated = offset == 1;
            item.partial = offset == 2;
            total.push(item);
        }
        series.total = total;
        let mut inbound = series.total.clone();
        inbound[0].min = 1;
        inbound[0].avg = 3.25;
        inbound[0].max = 5;
        inbound[1].samples_expected = 4;
        series.classes.insert(ConnectionClass::Inbound, inbound);
        series.subjects.insert(
            (ConnectionClass::Inbound, "endpoint-a".to_string()),
            vec![series.total[0].clone(), series.total[2].clone()],
        );
        series
    }

    #[test]
    fn compact_projection_preserves_every_bucket_value() {
        let series = five_minute_series();
        let snapshot = snapshot(&series, HistoryWindow::Days7, Some(Resolution::FiveMinute));
        let legacy = legacy_view(&snapshot);
        let compact = compact_history(&snapshot, 300);

        assert_eq!(compact.window, legacy.window);
        assert_eq!(compact.window_start, legacy.window_start);
        assert_eq!(compact.window_end, legacy.window_end);
        assert_eq!(compact.quality, legacy.quality);
        assert_eq!(compact.truncated_buckets, vec![1]);
        assert_eq!(compact.partial_buckets.len(), 1);
        assert_eq!(compact.partial_buckets[0].index, 2);
        assert_eq!(compact.partial_buckets[0].reason, "partial_read");

        let legacy_index = |start: &str| index_of(start, &legacy.window_start, 300);
        for (index, point) in legacy.total.points.iter().enumerate() {
            assert_eq!(
                compact.total.columns.at[index],
                legacy_index(&point.bucket_start)
            );
            assert_eq!(compact.total.columns.max[index], point.max);
            assert_eq!(
                compact.total.columns.min.as_ref().expect("min")[index],
                point.min
            );
            assert_eq!(
                compact.total.columns.avg.as_ref().expect("avg")[index],
                point.avg
            );
            assert_eq!(
                compact.total.columns.actual.as_ref().expect("actual")[index],
                point.samples_actual
            );
        }
        assert_eq!(
            compact.total.columns.expected,
            Some(CompactExpected::Uniform(5))
        );
        assert_eq!(
            compact.classes[0].columns.expected,
            Some(CompactExpected::PerBucket(vec![5, 4, 5]))
        );
        for (index, series) in legacy.classes.iter().enumerate() {
            let compact = &compact.classes[index];
            assert_eq!(compact.class, series.class);
            assert_eq!(compact.approximate, series.approximate);
            assert_eq!(compact.columns.at.len(), series.points.len());
            assert_eq!(compact.columns.max[0], series.points[0].max);
            assert_eq!(
                compact.columns.avg.as_ref().expect("avg")[0],
                series.points[0].avg
            );
        }
        let subject = &compact.subjects[0];
        assert_eq!(subject.subject, "endpoint-a");
        assert_eq!(subject.columns.at, vec![0, 2]);
        assert_eq!(subject.columns.max, vec![9, 11]);
    }

    #[test]
    fn one_minute_projection_omits_derived_columns() {
        let start = base();
        let mut series = PointSeries::default();
        series.total = (0..3)
            .map(|offset| {
                let mut item = point(start + Duration::minutes(offset), 0, 0.0, offset as u32);
                item.samples_expected = 1;
                item.samples_actual = 1;
                item.min = item.max;
                item.avg = f64::from(item.max);
                item
            })
            .collect();
        let snapshot = snapshot(&series, HistoryWindow::Hours24, None);
        let legacy = legacy_view(&snapshot);
        let compact = compact_history(&snapshot, 60);

        assert_eq!(compact.series_grid.step_seconds, 60);
        assert_eq!(compact.total.columns.at.len(), 3);
        assert_eq!(compact.total.columns.max, vec![0, 1, 2]);
        assert!(compact.total.columns.min.is_none());
        assert!(compact.total.columns.avg.is_none());
        assert!(compact.total.columns.actual.is_none());
        assert!(compact.total.columns.expected.is_none());
        for (index, point) in legacy.total.points.iter().enumerate() {
            assert_eq!(compact.total.columns.max[index], point.max);
            assert_eq!(point.min, point.max);
        }
    }

    #[test]
    fn endpoint_series_fold_to_the_resolved_step() {
        let origin = base();
        let series = vec![TcpConnectionUsageEndpointSeries {
            endpoint_id: "endpoint-a".to_string(),
            endpoint_tag: "vless".to_string(),
            port: 443,
            series: (0..10)
                .map(|offset| TcpConnectionUsageSeriesPoint {
                    minute: (origin + Duration::minutes(offset))
                        .to_rfc3339_opts(SecondsFormat::Secs, true),
                    count: offset as u32,
                })
                .collect(),
        }];

        let compact = compact_endpoint_series(&series, origin, origin + Duration::minutes(9), 300);
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0].start, 0);
        assert_eq!(compact[0].count, vec![4, 9]);
        assert_eq!(compact[0].port, 443);
    }

    #[test]
    fn endpoint_series_clip_buckets_before_the_grid_origin() {
        let origin = base() + Duration::minutes(5);
        let series = vec![TcpConnectionUsageEndpointSeries {
            endpoint_id: "endpoint-a".to_string(),
            endpoint_tag: "vless".to_string(),
            port: 443,
            series: (0..10)
                .map(|offset| TcpConnectionUsageSeriesPoint {
                    minute: (origin - Duration::minutes(5) + Duration::minutes(offset))
                        .to_rfc3339_opts(SecondsFormat::Secs, true),
                    count: offset as u32,
                })
                .collect(),
        }];

        let compact = compact_endpoint_series(&series, origin, origin + Duration::minutes(4), 60);
        assert_eq!(compact[0].start, 0);
        assert_eq!(compact[0].count, vec![5, 6, 7, 8, 9]);
    }

    #[test]
    fn daily_projection_uses_day_buckets() {
        let series = window_series(2, 1440, 4, 2);
        let snapshot = snapshot(&series, HistoryWindow::Days30, Some(Resolution::Daily));
        let compact = compact_history(&snapshot, 86_400);
        assert_eq!(compact.series_grid.step_seconds, 86_400);
        assert_eq!(compact.total.columns.at, vec![0, 1]);
        assert_eq!(
            compact.total.columns.expected,
            Some(CompactExpected::Uniform(1440))
        );
        assert_eq!(compact.classes.len(), 4);
    }

    #[test]
    fn compact_json_keeps_the_wire_contract() {
        let series = five_minute_series();
        let snapshot = snapshot(&series, HistoryWindow::Days7, Some(Resolution::FiveMinute));
        let compact = compact_history(&snapshot, 300);
        let value = serde_json::to_value(&compact).expect("serialize");

        assert_eq!(value["series_encoding"], "compact");
        assert_eq!(value["series_grid"]["step_seconds"], 300);
        assert!(value["total"].get("points").is_none());
        assert!(value["total"]["at"].is_array());
        assert!(value["total"]["min"].is_array());
        assert_eq!(value["truncated_buckets"], serde_json::json!([1]));
        assert_eq!(value["partial_buckets"][0]["index"], 2);
        assert_eq!(value["partial_buckets"][0]["reason"], "partial_read");
    }

    fn window_series(
        buckets: usize,
        step_minutes: i64,
        class_count: usize,
        subject_count: usize,
    ) -> PointSeries {
        let start = base();
        let mut series = PointSeries::default();
        series.total = (0..buckets)
            .map(|index| {
                let value = (index % 17) as u32;
                Point {
                    bucket_start: start + Duration::minutes(step_minutes * index as i64),
                    min: value,
                    avg: f64::from(value),
                    max: value,
                    samples_expected: step_minutes as u32,
                    samples_actual: step_minutes as u32,
                    truncated: false,
                    partial: false,
                }
            })
            .collect();
        let classes = [
            ConnectionClass::Inbound,
            ConnectionClass::ControlPlane,
            ConnectionClass::OutboundRuntime,
            ConnectionClass::OutboundOther,
        ];
        for class in classes.into_iter().take(class_count) {
            series.classes.insert(class, series.total.clone());
        }
        for index in 0..subject_count {
            series.subjects.insert(
                (ConnectionClass::Inbound, format!("endpoint-{index}")),
                series.total.clone(),
            );
        }
        series
    }

    #[test]
    fn compact_projection_fits_the_wire_budget() {
        let series = window_series(1440, 1, 4, 6);
        let hourly = snapshot(&series, HistoryWindow::Hours24, None);
        let legacy = serde_json::to_vec(&legacy_view(&hourly)).expect("legacy");
        let compact = serde_json::to_vec(&compact_history(&hourly, 60)).expect("compact");
        assert!(legacy.len() > 1_500_000, "legacy {} bytes", legacy.len());
        assert!(
            compact.len() < 400 * 1024,
            "compact {} bytes",
            compact.len()
        );

        let series = window_series(2016, 5, 4, 6);
        let weekly = snapshot(&series, HistoryWindow::Days7, Some(Resolution::FiveMinute));
        let legacy = serde_json::to_vec(&legacy_view(&weekly)).expect("legacy");
        let compact = serde_json::to_vec(&compact_history(&weekly, 300)).expect("compact");
        assert!(legacy.len() > 1_000_000, "legacy {} bytes", legacy.len());
        assert!(
            compact.len() < 900 * 1024,
            "compact {} bytes",
            compact.len()
        );
    }

    #[test]
    fn window_alignment_uses_the_first_observed_bucket() {
        let start = base() + Duration::minutes(7);
        let mut series = PointSeries::default();
        series.total = vec![
            point(start, 1, 1.0, 1),
            point(start + Duration::minutes(5), 2, 2.0, 2),
        ];
        let snapshot = snapshot(&series, HistoryWindow::Days7, Some(Resolution::FiveMinute));
        let compact = compact_history(&snapshot, 300);
        assert_eq!(compact.total.columns.at, vec![0, 1]);
        assert_eq!(
            compact.window_start,
            snapshot
                .window_start
                .to_rfc3339_opts(SecondsFormat::Secs, true)
        );
    }
}
