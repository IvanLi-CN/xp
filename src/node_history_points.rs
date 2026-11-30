//! Builds five-minute and daily Traffic Series points from rollup buckets.

use chrono::{DateTime, Utc};

use super::{
    ChronoDuration, NodeTrafficBucket, NodeTrafficDailyBucket, TRAFFIC_ROLLUP_BUCKET_SECS,
    TrafficSeriesPoint, rfc3339,
};

pub(crate) fn traffic_point_from_five_minute(
    bucket: Option<&NodeTrafficBucket>,
    start: DateTime<Utc>,
    is_current_day: bool,
) -> TrafficSeriesPoint {
    let end = start + ChronoDuration::seconds(TRAFFIC_ROLLUP_BUCKET_SECS);
    traffic_point(
        rfc3339(start),
        rfc3339(end),
        bucket.and_then(|bucket| bucket.uplink_bytes),
        bucket.and_then(|bucket| bucket.downlink_bytes),
        bucket.is_some_and(|bucket| bucket.complete),
        is_current_day,
    )
}

pub(crate) fn traffic_point_from_daily(
    bucket: Option<&NodeTrafficDailyBucket>,
    date: chrono::NaiveDate,
    is_current_day: bool,
) -> TrafficSeriesPoint {
    let start = date.and_hms_opt(0, 0, 0).unwrap().and_utc();
    let end = (date + chrono::Days::new(1))
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    traffic_point(
        rfc3339(start),
        rfc3339(end),
        bucket.and_then(|bucket| bucket.uplink_bytes),
        bucket.and_then(|bucket| bucket.downlink_bytes),
        bucket.is_some_and(|bucket| bucket.complete),
        is_current_day,
    )
}

pub(crate) fn traffic_point(
    start_at: String,
    end_at: String,
    uplink_bytes: Option<u64>,
    downlink_bytes: Option<u64>,
    complete: bool,
    is_current_day: bool,
) -> TrafficSeriesPoint {
    TrafficSeriesPoint {
        start_at,
        end_at,
        total_bytes: uplink_bytes
            .zip(downlink_bytes)
            .map(|(up, down)| up.saturating_add(down)),
        uplink_bytes,
        downlink_bytes,
        complete,
        is_current_day,
    }
}
