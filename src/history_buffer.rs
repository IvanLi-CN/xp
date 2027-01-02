use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) const UPTIME_STORE: &str = "uptime";
pub(crate) const RESOURCE_STORE: &str = "resource";
pub(crate) const TCP_STORE: &str = "tcp";

pub(crate) const UPTIME_MAX_ENTRIES: u64 = 100_000;
pub(crate) const UPTIME_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const RESOURCE_MAX_ENTRIES: u64 = 1_440;
pub(crate) const RESOURCE_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const TCP_MAX_ENTRIES: u64 = 1_000_000;
pub(crate) const TCP_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) const UPTIME_RETENTION_SECONDS: u64 = 24 * 60 * 60;
pub(crate) const RESOURCE_RETENTION_SECONDS: u64 = 24 * 60 * 60;
pub(crate) const TCP_RETENTION_SECONDS: u64 = 90 * 24 * 60 * 60;

pub(crate) fn current_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn apply_drop_stats(
    stats: &mut BufferDropStats,
    dropped_entries: u64,
    dropped_bytes: u64,
    now_unix_seconds: u64,
) {
    if dropped_entries == 0 && dropped_bytes == 0 {
        return;
    }
    stats.dropped_entries = stats.dropped_entries.saturating_add(dropped_entries);
    stats.dropped_bytes = stats.dropped_bytes.saturating_add(dropped_bytes);
    stats.last_drop_timestamp_seconds = Some(now_unix_seconds);
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct HistoryBufferStatus {
    pub store: String,
    pub entries: u64,
    pub bytes: u64,
    pub capacity_entries: u64,
    pub capacity_bytes: u64,
    pub dropped_oldest_total: u64,
    pub dropped_oldest_bytes_total: u64,
    pub last_drop_timestamp_seconds: Option<u64>,
    pub retention_seconds: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BufferDropStats {
    pub dropped_entries: u64,
    pub dropped_bytes: u64,
    pub last_drop_timestamp_seconds: Option<u64>,
}

pub(crate) fn ensure_stats_table(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS history_buffer_stats (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            dropped_entries INTEGER NOT NULL DEFAULT 0,
            dropped_bytes INTEGER NOT NULL DEFAULT 0,
            last_drop_timestamp_seconds INTEGER
        );",
    )
}

pub(crate) fn load_stats(connection: &Connection) -> rusqlite::Result<BufferDropStats> {
    connection
        .query_row(
            "SELECT dropped_entries, dropped_bytes, last_drop_timestamp_seconds
             FROM history_buffer_stats WHERE singleton = 1",
            [],
            |row| {
                Ok(BufferDropStats {
                    dropped_entries: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                    dropped_bytes: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    last_drop_timestamp_seconds: row
                        .get::<_, Option<i64>>(2)?
                        .and_then(|value| u64::try_from(value).ok()),
                })
            },
        )
        .optional()
        .map(Option::unwrap_or_default)
}

pub(crate) fn record_drop(
    connection: &Connection,
    dropped_entries: u64,
    dropped_bytes: u64,
    now_unix_seconds: u64,
) -> rusqlite::Result<()> {
    if dropped_entries == 0 && dropped_bytes == 0 {
        return Ok(());
    }
    connection.execute(
        "INSERT INTO history_buffer_stats
            (singleton, dropped_entries, dropped_bytes, last_drop_timestamp_seconds)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(singleton) DO UPDATE SET
            dropped_entries = dropped_entries + excluded.dropped_entries,
            dropped_bytes = dropped_bytes + excluded.dropped_bytes,
            last_drop_timestamp_seconds = excluded.last_drop_timestamp_seconds",
        params![
            i64::try_from(dropped_entries).unwrap_or(i64::MAX),
            i64::try_from(dropped_bytes).unwrap_or(i64::MAX),
            i64::try_from(now_unix_seconds).unwrap_or(i64::MAX),
        ],
    )?;
    Ok(())
}

pub(crate) fn status(
    store: &str,
    entries: u64,
    bytes: u64,
    capacity_entries: u64,
    capacity_bytes: u64,
    retention_seconds: u64,
    stats: BufferDropStats,
) -> HistoryBufferStatus {
    HistoryBufferStatus {
        store: store.to_owned(),
        entries,
        bytes,
        capacity_entries,
        capacity_bytes,
        dropped_oldest_total: stats.dropped_entries,
        dropped_oldest_bytes_total: stats.dropped_bytes,
        last_drop_timestamp_seconds: stats.last_drop_timestamp_seconds,
        retention_seconds,
    }
}

pub(crate) fn render_metrics(statuses: &[HistoryBufferStatus]) -> String {
    const FAMILIES: [(&str, &str, &str); 7] = [
        (
            "xp_history_buffer_entries",
            "Current local history buffer entries.",
            "gauge",
        ),
        (
            "xp_history_buffer_bytes",
            "Current local history buffer bytes.",
            "gauge",
        ),
        (
            "xp_history_buffer_capacity_entries",
            "Local history buffer entry capacity.",
            "gauge",
        ),
        (
            "xp_history_buffer_capacity_bytes",
            "Local history buffer byte capacity.",
            "gauge",
        ),
        (
            "xp_history_buffer_dropped_oldest_total",
            "Total entries evicted oldest-first from local history buffers.",
            "counter",
        ),
        (
            "xp_history_buffer_dropped_oldest_bytes_total",
            "Total bytes evicted oldest-first from local history buffers.",
            "counter",
        ),
        (
            "xp_history_buffer_last_drop_timestamp_seconds",
            "Unix timestamp of the last oldest-first eviction, or zero when none occurred.",
            "gauge",
        ),
    ];
    let mut body = String::new();
    for (name, help, kind) in FAMILIES {
        body.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
        for status in statuses {
            let value = match name {
                "xp_history_buffer_entries" => status.entries,
                "xp_history_buffer_bytes" => status.bytes,
                "xp_history_buffer_capacity_entries" => status.capacity_entries,
                "xp_history_buffer_capacity_bytes" => status.capacity_bytes,
                "xp_history_buffer_dropped_oldest_total" => status.dropped_oldest_total,
                "xp_history_buffer_dropped_oldest_bytes_total" => status.dropped_oldest_bytes_total,
                "xp_history_buffer_last_drop_timestamp_seconds" => {
                    status.last_drop_timestamp_seconds.unwrap_or(0)
                }
                _ => 0,
            };
            body.push_str(&format!("{name}{{store=\"{}\"}} {value}\n", status.store));
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(
        store: &str,
        entries: u64,
        bytes: u64,
        dropped: u64,
        last: Option<u64>,
    ) -> HistoryBufferStatus {
        HistoryBufferStatus {
            store: store.to_owned(),
            entries,
            bytes,
            capacity_entries: 10,
            capacity_bytes: 1_024,
            dropped_oldest_total: dropped,
            dropped_oldest_bytes_total: dropped * 2,
            last_drop_timestamp_seconds: last,
            retention_seconds: 60,
        }
    }

    #[test]
    fn render_metrics_freezes_families_types_and_values() {
        let body = render_metrics(&[
            status("uptime", 1, 20, 2, Some(100)),
            status("resource", 3, 40, 0, None),
            status("tcp", 5, 60, 4, Some(200)),
        ]);
        let declared: Vec<&str> = body
            .lines()
            .filter_map(|line| line.strip_prefix("# TYPE "))
            .map(|line| line.split(' ').next().unwrap_or_default())
            .collect();
        assert_eq!(
            declared,
            [
                "xp_history_buffer_entries",
                "xp_history_buffer_bytes",
                "xp_history_buffer_capacity_entries",
                "xp_history_buffer_capacity_bytes",
                "xp_history_buffer_dropped_oldest_total",
                "xp_history_buffer_dropped_oldest_bytes_total",
                "xp_history_buffer_last_drop_timestamp_seconds",
            ]
        );
        assert!(body.contains("# TYPE xp_history_buffer_entries gauge\n"));
        assert!(body.contains("# TYPE xp_history_buffer_dropped_oldest_total counter\n"));
        assert!(body.contains("# TYPE xp_history_buffer_dropped_oldest_bytes_total counter\n"));
        assert!(body.contains("xp_history_buffer_entries{store=\"uptime\"} 1\n"));
        assert!(body.contains("xp_history_buffer_bytes{store=\"tcp\"} 60\n"));
        assert!(body.contains("xp_history_buffer_dropped_oldest_total{store=\"uptime\"} 2\n"));
        assert!(
            body.contains("xp_history_buffer_last_drop_timestamp_seconds{store=\"resource\"} 0\n")
        );
    }

    #[test]
    fn drop_stats_persist_and_accumulate_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffer.sqlite3");
        {
            let connection = Connection::open(&path).unwrap();
            ensure_stats_table(&connection).unwrap();
            record_drop(&connection, 2, 100, 1_000).unwrap();
            record_drop(&connection, 3, 200, 2_000).unwrap();
        }
        let connection = Connection::open(&path).unwrap();
        let stats = load_stats(&connection).unwrap();
        assert_eq!(stats.dropped_entries, 5);
        assert_eq!(stats.dropped_bytes, 300);
        assert_eq!(stats.last_drop_timestamp_seconds, Some(2_000));
    }
}
