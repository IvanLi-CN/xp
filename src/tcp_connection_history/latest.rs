use super::{StoredMinute, TcpConnectionHistoryError, TcpConnectionHistoryStore, floor_minute};
use chrono::{Duration, Utc};
use std::path::Path;

/// Latest recorded full-minute header for one node, used by the Prometheus exporter.
pub fn local_latest_minute(
    data_dir: &Path,
    node_id: &str,
) -> Result<Option<StoredMinute>, TcpConnectionHistoryError> {
    let store = TcpConnectionHistoryStore::open(data_dir)?;
    let now = floor_minute(Utc::now());
    let mut minutes = store.load_minutes(node_id, now - Duration::days(7), now)?;
    Ok(minutes.pop())
}
