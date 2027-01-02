use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use chrono::{DateTime, Duration, Timelike as _, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{
    config::Config,
    domain::{Endpoint, EndpointKind},
    history_buffer::{
        self, BufferDropStats, TCP_MAX_BYTES, TCP_MAX_ENTRIES, TCP_RETENTION_SECONDS, TCP_STORE,
    },
    sqlite_maintenance::{DRAIN_VACUUM_PAGES, INCREMENTAL_VACUUM_PAGES, maintain_local_sqlite},
    tcp_connection_usage::{
        PersistedTcpConnectionUsage, TcpConnectionMinuteSample, TcpConnectionUsageWarning,
    },
};

use buffer::{enforce_buffer_cap_with_limits, tcp_buffer_bytes};

mod buffer;
mod collector;
mod rollup;
#[cfg(test)]
mod test_support;

pub use collector::{
    ControlListener, ProcTcpRow, collect_full_site_minute, control_listeners, resolve_runtime_uids,
};
pub use rollup::{
    Point, PointSeries, Resolution, aggregate_points, floor_bucket, load_rollups, minute_series,
};
pub const MINUTES_WINDOW: usize = 7 * 24 * 60;
pub const MAX_ESTABLISHED_TCP_CONNECTIONS: usize = 16_384;
const STORE_FILE: &str = "tcp_connections.sqlite3";
const LEGACY_IMPORT_MARKER: &str = "legacy_import_v1";
const RAW_DRAIN_THRESHOLD: u64 = 96 * 1024 * 1024 * 80;

#[derive(Clone, Copy)]
struct CachedTcpBuffer {
    entries: u64,
    bytes: u64,
    stats: BufferDropStats,
}

static TCP_BUFFER_CACHE: LazyLock<Mutex<BTreeMap<PathBuf, CachedTcpBuffer>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ConnectionClass {
    #[serde(rename = "inbound")]
    Inbound,
    #[serde(rename = "control_plane")]
    ControlPlane,
    #[serde(rename = "outbound_runtime")]
    OutboundRuntime,
    #[serde(rename = "outbound_other")]
    OutboundOther,
}

impl ConnectionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbound => "inbound",
            Self::ControlPlane => "control_plane",
            Self::OutboundRuntime => "outbound_runtime",
            Self::OutboundOther => "outbound_other",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inbound" => Some(Self::Inbound),
            "control_plane" => Some(Self::ControlPlane),
            "outbound_runtime" => Some(Self::OutboundRuntime),
            "outbound_other" => Some(Self::OutboundOther),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullSiteMinuteSample {
    pub counts: BTreeMap<(ConnectionClass, String), u32>,
    pub total: u32,
    pub truncated: bool,
    pub partial: bool,
    pub classes_observed: Vec<ConnectionClass>,
}

impl FullSiteMinuteSample {
    pub fn new(
        counts: BTreeMap<(ConnectionClass, String), u32>,
        truncated: bool,
        partial: bool,
        classes_observed: Vec<ConnectionClass>,
    ) -> Self {
        let total = counts.values().copied().sum();
        Self {
            counts,
            total,
            truncated,
            partial,
            classes_observed,
        }
    }

    pub fn class_total(&self, class: ConnectionClass) -> u32 {
        self.counts
            .iter()
            .filter(|((item_class, _), _)| *item_class == class)
            .map(|(_, count)| *count)
            .sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMinute {
    pub minute: DateTime<Utc>,
    pub total: u32,
    pub truncated: bool,
    pub partial: bool,
    pub classes_observed: Vec<ConnectionClass>,
    pub counts: BTreeMap<(ConnectionClass, String), u32>,
}

#[derive(Debug)]
pub enum TcpConnectionHistoryError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
    Unsupported(String),
}

impl std::fmt::Display for TcpConnectionHistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::Unsupported(message) => write!(f, "unsupported: {message}"),
        }
    }
}

impl std::error::Error for TcpConnectionHistoryError {}

impl From<io::Error> for TcpConnectionHistoryError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<rusqlite::Error> for TcpConnectionHistoryError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

pub struct TcpConnectionHistoryStore {
    conn: Connection,
    data_dir: PathBuf,
    buffer_entries: u64,
    buffer_bytes: u64,
    buffer_stats: BufferDropStats,
    max_entries: u64,
    max_bytes: u64,
}

impl TcpConnectionHistoryStore {
    pub fn open(data_dir: &Path) -> Result<Self, TcpConnectionHistoryError> {
        let conn = Connection::open(data_dir.join(STORE_FILE))?;
        crate::sqlite_maintenance::configure_local_sqlite(&conn)?;
        conn.execute_batch(
            "PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS minute_header (
                 node_id TEXT NOT NULL,
                 minute_unix INTEGER NOT NULL,
                 total INTEGER NOT NULL,
                 truncated INTEGER NOT NULL,
                 partial INTEGER NOT NULL,
                 classes_observed TEXT NOT NULL,
                 PRIMARY KEY (node_id, minute_unix)
             );
             CREATE TABLE IF NOT EXISTS minute_subject (
                 node_id TEXT NOT NULL,
                 minute_unix INTEGER NOT NULL,
                 class TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 count INTEGER NOT NULL,
                 PRIMARY KEY (node_id, minute_unix, class, subject)
             );
             CREATE INDEX IF NOT EXISTS minute_subject_lookup
                 ON minute_subject (node_id, minute_unix);
             CREATE TABLE IF NOT EXISTS rollup_bucket (
                 node_id TEXT NOT NULL,
                 resolution TEXT NOT NULL,
                 bucket_unix INTEGER NOT NULL,
                 class TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 min INTEGER NOT NULL,
                 avg REAL NOT NULL,
                 max INTEGER NOT NULL,
                 samples_expected INTEGER NOT NULL,
                 samples_actual INTEGER NOT NULL,
                 truncated INTEGER NOT NULL,
                 partial INTEGER NOT NULL,
                 legacy_inbound_only INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (node_id, resolution, bucket_unix, class, subject)
             );
             CREATE INDEX IF NOT EXISTS rollup_lookup
                 ON rollup_bucket (node_id, resolution, bucket_unix);
             CREATE TABLE IF NOT EXISTS history_metadata (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;
        let has_legacy_column: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('rollup_bucket')
                           WHERE name = 'legacy_inbound_only')",
            [],
            |row| row.get(0),
        )?;
        if !has_legacy_column {
            conn.execute(
                "ALTER TABLE rollup_bucket
                 ADD COLUMN legacy_inbound_only INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        history_buffer::ensure_stats_table(&conn)?;
        let key = cache_key(data_dir);
        let cached = TCP_BUFFER_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .copied();
        let buffer_entries = match cached {
            Some(cached) => cached.entries,
            None => tcp_buffer_entries(&conn)?,
        };
        let buffer_bytes = tcp_buffer_bytes(&conn)?;
        let buffer_stats = match cached {
            Some(cached) => cached.stats,
            None => history_buffer::load_stats(&conn)?,
        };
        let store = Self {
            conn,
            data_dir: data_dir.to_path_buf(),
            buffer_entries,
            buffer_bytes,
            buffer_stats,
            max_entries: TCP_MAX_ENTRIES,
            max_bytes: TCP_MAX_BYTES,
        };
        store.publish_buffer_cache();
        Ok(store)
    }

    pub fn record_minute(
        &mut self,
        node_id: &str,
        minute: DateTime<Utc>,
        sample: &FullSiteMinuteSample,
    ) -> Result<(), TcpConnectionHistoryError> {
        let minute = floor_minute(minute);
        let minute_unix = minute.timestamp();
        let observed = serde_json::to_string(
            &sample
                .classes_observed
                .iter()
                .map(|class| class.as_str())
                .collect::<Vec<_>>(),
        )
        .map_err(|err| TcpConnectionHistoryError::Unsupported(err.to_string()))?;

        let tx = self.conn.transaction()?;
        let mut removed = tx.execute(
            "DELETE FROM minute_header WHERE node_id = ?1 AND minute_unix = ?2",
            params![node_id, minute_unix],
        )? as u64;
        removed = removed.saturating_add(tx.execute(
            "DELETE FROM minute_subject WHERE node_id = ?1 AND minute_unix = ?2",
            params![node_id, minute_unix],
        )? as u64);
        tx.execute(
            "INSERT INTO minute_header
             (node_id, minute_unix, total, truncated, partial, classes_observed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                node_id,
                minute_unix,
                i64::from(sample.total),
                sample.truncated as i64,
                sample.partial as i64,
                observed
            ],
        )?;
        let mut inserted = 1_u64;
        for ((class, subject), count) in &sample.counts {
            if *count == 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO minute_subject (node_id, minute_unix, class, subject, count)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    node_id,
                    minute_unix,
                    class.as_str(),
                    subject.as_str(),
                    i64::from(*count)
                ],
            )?;
            inserted = inserted.saturating_add(1);
        }
        let cutoff = (minute - Duration::days(7)).timestamp();
        removed = removed.saturating_add(tx.execute(
            "DELETE FROM minute_header WHERE node_id = ?1 AND minute_unix < ?2",
            params![node_id, cutoff],
        )? as u64);
        removed = removed.saturating_add(tx.execute(
            "DELETE FROM minute_subject WHERE node_id = ?1 AND minute_unix < ?2",
            params![node_id, cutoff],
        )? as u64);
        tx.commit()?;
        self.buffer_entries = update_entry_count(self.buffer_entries, inserted, removed);
        let max_entries = self.max_entries;
        let max_bytes = self.max_bytes;
        enforce_buffer_cap_with_limits(
            &mut self.conn,
            &self.data_dir,
            max_entries,
            max_bytes,
            &mut self.buffer_entries,
            &mut self.buffer_stats,
        )?;
        self.refresh_buffer_cache();
        Ok(())
    }

    /// Imports the legacy inbound-only JSON view once. Existing full-class minutes are never
    /// overwritten, and the mirror stops being a data source after the marker is written.
    pub fn import_legacy(
        &mut self,
        node_id: &str,
        usage: &PersistedTcpConnectionUsage,
    ) -> Result<bool, TcpConnectionHistoryError> {
        let tx = self.conn.transaction()?;
        let marker: Option<String> = tx
            .query_row(
                "SELECT value FROM history_metadata WHERE key = ?1",
                params![LEGACY_IMPORT_MARKER],
                |row| row.get(0),
            )
            .optional()?;
        if marker.is_some() {
            return Ok(false);
        }
        let Some(latest) = usage.latest_minute_dt() else {
            tx.execute(
                "INSERT OR REPLACE INTO history_metadata (key, value) VALUES (?1, ?2)",
                params![LEGACY_IMPORT_MARKER, "1"],
            )?;
            tx.commit()?;
            return Ok(false);
        };

        let mut inserted = false;
        let mut inserted_rows = 0_u64;
        let mut imported_minutes = Vec::new();
        for index in 0..MINUTES_WINDOW {
            let minute = latest - Duration::minutes((MINUTES_WINDOW - 1 - index) as i64);
            let minute_unix = minute.timestamp();
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM minute_header WHERE node_id = ?1 AND minute_unix = ?2",
                    params![node_id, minute_unix],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                continue;
            }

            let mut counts = BTreeMap::new();
            let mut total = 0_u32;
            for endpoint in usage
                .endpoints
                .values()
                .filter(|endpoint| endpoint.node_id == node_id)
            {
                let Some(count) = endpoint
                    .counts
                    .get(index)
                    .copied()
                    .filter(|count| *count > 0)
                else {
                    continue;
                };
                total = total.saturating_add(u32::from(count));
                counts.insert(
                    (ConnectionClass::Inbound, endpoint.endpoint_id.clone()),
                    u32::from(count),
                );
            }
            if total == 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO minute_header
                 (node_id, minute_unix, total, truncated, partial, classes_observed)
                 VALUES (?1, ?2, ?3, 0, 1, ?4)",
                params![
                    node_id,
                    minute_unix,
                    i64::from(total),
                    serde_json::json!(["inbound"]).to_string()
                ],
            )?;
            inserted_rows = inserted_rows.saturating_add(1);
            for ((class, subject), count) in counts {
                tx.execute(
                    "INSERT INTO minute_subject (node_id, minute_unix, class, subject, count)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        node_id,
                        minute_unix,
                        class.as_str(),
                        subject.as_str(),
                        i64::from(count)
                    ],
                )?;
                inserted_rows = inserted_rows.saturating_add(1);
            }
            inserted = true;
            imported_minutes.push(minute);
        }
        tx.execute(
            "INSERT OR REPLACE INTO history_metadata (key, value) VALUES (?1, ?2)",
            params![LEGACY_IMPORT_MARKER, "1"],
        )?;
        tx.commit()?;
        self.buffer_entries = self.buffer_entries.saturating_add(inserted_rows);
        if imported_minutes.is_empty() {
            self.refresh_buffer_cache();
        } else {
            self.refresh_rollups_for_minutes(node_id, &imported_minutes)?;
        }
        Ok(inserted)
    }

    pub fn load_minutes(
        &self,
        node_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<StoredMinute>, TcpConnectionHistoryError> {
        let headers = {
            let mut stmt = self.conn.prepare(
                "SELECT minute_unix, total, truncated, partial, classes_observed
                 FROM minute_header
                 WHERE node_id = ?1 AND minute_unix >= ?2 AND minute_unix <= ?3
                 ORDER BY minute_unix",
            )?;
            let rows = stmt.query_map(
                params![node_id, start.timestamp(), end.timestamp()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let mut minutes = Vec::with_capacity(headers.len());
        for (minute_unix, total, truncated, partial, observed) in headers {
            let Some(minute) = DateTime::from_timestamp(minute_unix, 0) else {
                continue;
            };
            let classes_observed = serde_json::from_str::<Vec<String>>(&observed)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|class| ConnectionClass::parse(&class))
                .collect::<Vec<_>>();
            let counts = {
                let mut stmt = self.conn.prepare(
                    "SELECT class, subject, count
                     FROM minute_subject
                     WHERE node_id = ?1 AND minute_unix = ?2",
                )?;
                let rows = stmt.query_map(params![node_id, minute_unix], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
                let mut counts = BTreeMap::new();
                for row in rows {
                    let (class, subject, count) = row?;
                    let Some(class) = ConnectionClass::parse(&class) else {
                        continue;
                    };
                    counts.insert((class, subject), count.max(0) as u32);
                }
                counts
            };
            minutes.push(StoredMinute {
                minute,
                total: total.max(0) as u32,
                truncated: truncated != 0,
                partial: partial != 0,
                classes_observed,
                counts,
            });
        }
        Ok(minutes)
    }

    /// Rebuild only the rollup buckets touched by one confirmed minute, then prune expired
    /// rollups. Full-retention rebuilds would rescan 10k raw minutes every minute.
    pub fn refresh_rollups_for_minute(
        &mut self,
        node_id: &str,
        minute: DateTime<Utc>,
    ) -> Result<(), TcpConnectionHistoryError> {
        let minute = floor_minute(minute);
        for (resolution, retention_days) in
            [(Resolution::FiveMinute, 7_i64), (Resolution::Daily, 90_i64)]
        {
            let bucket_start = floor_bucket(minute, resolution);
            let retention_cutoff =
                floor_bucket(minute - Duration::days(retention_days), resolution).timestamp();
            self.refresh_rollup_bucket(node_id, resolution, bucket_start, retention_cutoff)?;
        }
        self.finish_rollup_refresh()
    }

    fn refresh_rollup_bucket(
        &mut self,
        node_id: &str,
        resolution: Resolution,
        bucket_start: DateTime<Utc>,
        retention_cutoff: i64,
    ) -> Result<(), TcpConnectionHistoryError> {
        let bucket_end = bucket_start + Duration::minutes(resolution.minutes() - 1);
        let raw = self.load_minutes(node_id, bucket_start, bucket_end)?;
        let series = aggregate_points(&raw, resolution, bucket_start, bucket_end);
        let tx = self.conn.transaction()?;
        let mut removed = tx.execute(
            "DELETE FROM rollup_bucket
             WHERE node_id = ?1 AND resolution = ?2 AND bucket_unix = ?3",
            params![node_id, resolution.as_str(), bucket_start.timestamp()],
        )? as u64;
        let mut inserted = 0_u64;
        {
            let mut insert = tx.prepare(
                "INSERT INTO rollup_bucket
                 (node_id, resolution, bucket_unix, class, subject, min, avg, max,
                  samples_expected, samples_actual, truncated, partial, legacy_inbound_only)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            let mut write_points =
                |class: &str, subject: &str, points: &[Point]| -> Result<(), rusqlite::Error> {
                    for point in points {
                        insert.execute(params![
                            node_id,
                            resolution.as_str(),
                            bucket_start.timestamp(),
                            class,
                            subject,
                            i64::from(point.min),
                            point.avg,
                            i64::from(point.max),
                            i64::from(point.samples_expected),
                            i64::from(point.samples_actual),
                            point.truncated as i64,
                            point.partial as i64,
                            series.legacy_inbound_only as i64,
                        ])?;
                        inserted = inserted.saturating_add(1);
                    }
                    Ok(())
                };
            write_points("*", "", &series.total)?;
            for (class, points) in &series.classes {
                write_points(class.as_str(), "", points)?;
            }
            for ((class, subject), points) in &series.subjects {
                write_points(class.as_str(), subject, points)?;
            }
        }
        removed = removed.saturating_add(tx.execute(
            "DELETE FROM rollup_bucket
             WHERE node_id = ?1 AND resolution = ?2 AND bucket_unix < ?3",
            params![node_id, resolution.as_str(), retention_cutoff],
        )? as u64);
        tx.commit()?;
        self.buffer_entries = update_entry_count(self.buffer_entries, inserted, removed);
        Ok(())
    }

    fn refresh_rollups_for_minutes(
        &mut self,
        node_id: &str,
        minutes: &[DateTime<Utc>],
    ) -> Result<(), TcpConnectionHistoryError> {
        if minutes.is_empty() {
            return Ok(());
        }
        for (resolution, retention_days) in
            [(Resolution::FiveMinute, 7_i64), (Resolution::Daily, 90_i64)]
        {
            let mut buckets = minutes
                .iter()
                .map(|minute| floor_bucket(*minute, resolution))
                .collect::<Vec<_>>();
            buckets.sort_unstable();
            buckets.dedup();
            for bucket_start in buckets {
                let retention_cutoff =
                    floor_bucket(bucket_start - Duration::days(retention_days), resolution)
                        .timestamp();
                self.refresh_rollup_bucket(node_id, resolution, bucket_start, retention_cutoff)?;
            }
        }
        self.finish_rollup_refresh()
    }

    fn finish_rollup_refresh(&mut self) -> Result<(), TcpConnectionHistoryError> {
        let max_entries = self.max_entries;
        let max_bytes = self.max_bytes;
        enforce_buffer_cap_with_limits(
            &mut self.conn,
            &self.data_dir,
            max_entries,
            max_bytes,
            &mut self.buffer_entries,
            &mut self.buffer_stats,
        )?;
        self.refresh_buffer_cache();
        Ok(())
    }

    pub fn load_rollup_series(
        &self,
        node_id: &str,
        resolution: Resolution,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<PointSeries, TcpConnectionHistoryError> {
        load_rollups(&self.conn, node_id, resolution, start, end)
    }

    pub fn raw_bytes(&self) -> Result<u64, TcpConnectionHistoryError> {
        let pages: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))?;
        let page_size: i64 = self
            .conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))?;
        Ok(pages.max(0) as u64 * page_size.max(0) as u64)
    }

    pub(crate) fn buffer_status(
        &self,
    ) -> Result<history_buffer::HistoryBufferStatus, TcpConnectionHistoryError> {
        Ok(history_buffer::status(
            TCP_STORE,
            self.buffer_entries,
            self.buffer_bytes,
            self.max_entries,
            self.max_bytes,
            TCP_RETENTION_SECONDS,
            self.buffer_stats,
        ))
    }

    fn publish_buffer_cache(&self) {
        let key = cache_key(&self.data_dir);
        TCP_BUFFER_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key,
                CachedTcpBuffer {
                    entries: self.buffer_entries,
                    bytes: self.buffer_bytes,
                    stats: self.buffer_stats,
                },
            );
    }

    fn refresh_buffer_cache(&mut self) {
        if let Ok(bytes) = tcp_buffer_bytes(&self.conn) {
            self.buffer_bytes = bytes;
        }
        self.publish_buffer_cache();
    }

    pub fn has_minute(
        &self,
        node_id: &str,
        minute: DateTime<Utc>,
    ) -> Result<bool, TcpConnectionHistoryError> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM minute_header WHERE node_id = ?1 AND minute_unix = ?2",
                params![node_id, floor_minute(minute).timestamp()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }
}

pub(crate) fn local_buffer_status(
    data_dir: &Path,
) -> Result<history_buffer::HistoryBufferStatus, TcpConnectionHistoryError> {
    let key = cache_key(data_dir);
    let cached = TCP_BUFFER_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .copied()
        .ok_or_else(|| {
            TcpConnectionHistoryError::Unsupported(
                "tcp buffer metrics cache is not initialized".into(),
            )
        })?;
    Ok(history_buffer::status(
        TCP_STORE,
        cached.entries,
        cached.bytes,
        TCP_MAX_ENTRIES,
        TCP_MAX_BYTES,
        TCP_RETENTION_SECONDS,
        cached.stats,
    ))
}

#[cfg(test)]
pub(crate) fn clear_buffer_cache_for(data_dir: &Path) {
    TCP_BUFFER_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&cache_key(data_dir));
}

pub(crate) fn warm_buffer_cache(
    data_dir: &Path,
) -> Result<history_buffer::HistoryBufferStatus, TcpConnectionHistoryError> {
    TcpConnectionHistoryStore::open(data_dir)?.buffer_status()
}

fn cache_key(data_dir: &Path) -> PathBuf {
    std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf())
}

fn update_entry_count(current: u64, inserted: u64, removed: u64) -> u64 {
    current.saturating_add(inserted).saturating_sub(removed)
}

fn tcp_buffer_entries(connection: &Connection) -> Result<u64, rusqlite::Error> {
    let count: i64 = connection.query_row(
        "SELECT (SELECT COUNT(*) FROM minute_header)
              + (SELECT COUNT(*) FROM minute_subject)
              + (SELECT COUNT(*) FROM rollup_bucket)",
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(count).unwrap_or(u64::MAX))
}

#[derive(Debug)]
pub struct MinuteSampling {
    pub legacy_samples: Vec<TcpConnectionMinuteSample>,
    pub full_site: Option<FullSiteMinuteSample>,
    pub linux_only: bool,
    pub warning: Option<TcpConnectionUsageWarning>,
}

fn tcp_listen_ports(endpoints: &[Endpoint]) -> BTreeMap<u16, String> {
    endpoints
        .iter()
        // Hysteria2 is QUIC/UDP-only and never owns inbound TCP connections. Including it
        // would steal attribution from a TCP endpoint that shares the same numeric port.
        .filter(|endpoint| endpoint.kind != EndpointKind::Hysteria2)
        .map(|endpoint| (endpoint.port, endpoint.endpoint_id.clone()))
        .collect()
}

pub fn sample_connections_minute(
    config: &Config,
    data_dir: &Path,
    node_id: &str,
    endpoints: &[Endpoint],
) -> MinuteSampling {
    if !cfg!(target_os = "linux") {
        return MinuteSampling {
            legacy_samples: Vec::new(),
            full_site: None,
            linux_only: false,
            warning: Some(TcpConnectionUsageWarning {
                code: "unsupported_platform".to_string(),
                message: "TCP connection count history is currently only supported on Linux nodes."
                    .to_string(),
            }),
        };
    }

    let listen_ports = tcp_listen_ports(endpoints);
    let (runtime_uids, runtime_unresolved) = resolve_runtime_uids(data_dir);
    match collect_full_site_minute(&listen_ports, &control_listeners(config), &runtime_uids) {
        Ok(mut sample) => {
            if runtime_unresolved {
                sample.partial = true;
            }
            let warning = if sample.truncated {
                Some(TcpConnectionUsageWarning {
                    code: "socket_inspection_truncated".to_string(),
                    message: "TCP socket inspection reached the row bound".to_string(),
                })
            } else if sample.partial {
                Some(TcpConnectionUsageWarning {
                    code: if runtime_unresolved {
                        "runtime_identity_unresolved"
                    } else {
                        "socket_inspection_partial"
                    }
                    .to_string(),
                    message: "TCP socket inspection was partial".to_string(),
                })
            } else {
                None
            };
            let counts_by_endpoint = sample
                .counts
                .iter()
                .filter_map(|((class, subject), count)| {
                    (*class == ConnectionClass::Inbound).then_some((subject.clone(), *count))
                })
                .collect::<BTreeMap<_, _>>();
            let legacy_samples = endpoints
                .iter()
                .map(|endpoint| TcpConnectionMinuteSample {
                    node_id: node_id.to_string(),
                    endpoint_id: endpoint.endpoint_id.clone(),
                    endpoint_tag: endpoint.tag.clone(),
                    port: endpoint.port,
                    count: counts_by_endpoint
                        .get(&endpoint.endpoint_id)
                        .copied()
                        .unwrap_or(0),
                })
                .collect();
            MinuteSampling {
                legacy_samples,
                full_site: Some(sample),
                linux_only: true,
                warning,
            }
        }
        Err(TcpConnectionHistoryError::Unsupported(message)) => MinuteSampling {
            legacy_samples: Vec::new(),
            full_site: None,
            linux_only: false,
            warning: Some(TcpConnectionUsageWarning {
                code: "unsupported_platform".to_string(),
                message,
            }),
        },
        Err(err) => MinuteSampling {
            legacy_samples: Vec::new(),
            full_site: None,
            linux_only: true,
            warning: Some(TcpConnectionUsageWarning {
                code: "socket_inspection_failed".to_string(),
                message: format!("Failed to inspect local TCP socket state: {err}"),
            }),
        },
    }
}

/// Query-time subject filter built from the Raft-backed deleted-endpoints registry.
pub fn deleted_subjects(
    deleted_endpoints: &std::collections::BTreeMap<String, crate::state::DeletedEndpointRecord>,
    node_id: &str,
) -> BTreeMap<ConnectionClass, Vec<String>> {
    let mut deleted = BTreeMap::<ConnectionClass, Vec<String>>::new();
    for (endpoint_id, record) in deleted_endpoints {
        if record.node_id == node_id {
            deleted
                .entry(ConnectionClass::Inbound)
                .or_default()
                .push(endpoint_id.clone());
        }
    }
    deleted
}

/// Removes registry-covered subjects from a series while leaving total and classes untouched.
pub fn filter_deleted_subjects(
    series: &mut PointSeries,
    deleted: &BTreeMap<ConnectionClass, Vec<String>>,
) {
    series.subjects.retain(|(class, subject), _| {
        !deleted
            .get(class)
            .is_some_and(|subjects| subjects.iter().any(|item| item == subject))
    });
}

/// Local series for one node and window. Returns the raw-minute series for 24h, the stored
/// rollup for 5m, and the stored rollup for daily.
pub fn local_series(
    data_dir: &Path,
    node_id: &str,
    window: Duration,
    resolution: Option<Resolution>,
    now: DateTime<Utc>,
) -> Result<PointSeries, TcpConnectionHistoryError> {
    let store = TcpConnectionHistoryStore::open(data_dir)?;
    let now = floor_minute(now);
    let start = now - window + Duration::minutes(1);
    match resolution {
        None => Ok(minute_series(&store.load_minutes(node_id, start, now)?)),
        Some(resolution) => {
            let bucket_start = floor_bucket(start, resolution);
            store.load_rollup_series(node_id, resolution, bucket_start, now)
        }
    }
}

pub fn persist_connections_minute(
    data_dir: &Path,
    node_id: &str,
    minute: DateTime<Utc>,
    legacy: &PersistedTcpConnectionUsage,
    sample: Option<&FullSiteMinuteSample>,
) -> Result<(), TcpConnectionHistoryError> {
    persist_connections_minute_with_threshold(
        data_dir,
        node_id,
        minute,
        legacy,
        sample,
        RAW_DRAIN_THRESHOLD,
    )
}

fn persist_connections_minute_with_threshold(
    data_dir: &Path,
    node_id: &str,
    minute: DateTime<Utc>,
    legacy: &PersistedTcpConnectionUsage,
    sample: Option<&FullSiteMinuteSample>,
    raw_drain_threshold: u64,
) -> Result<(), TcpConnectionHistoryError> {
    let mut store = TcpConnectionHistoryStore::open(data_dir)?;
    store.import_legacy(node_id, legacy)?;
    let Some(sample) = sample else {
        return Ok(());
    };
    // Reclaim free pages before writing when the raw file reaches the maintenance threshold.
    // This never skips the minute: the bounded buffer cap evicts oldest entries instead.
    if store.raw_bytes()?.saturating_mul(100) >= raw_drain_threshold {
        maintain_local_sqlite(&store.conn, &store.data_dir, DRAIN_VACUUM_PAGES, true);
        store.refresh_buffer_cache();
    }
    store.record_minute(node_id, minute, sample)?;
    store.refresh_rollups_for_minute(node_id, minute)?;
    maintain_local_sqlite(&store.conn, &store.data_dir, INCREMENTAL_VACUUM_PAGES, true);
    store.refresh_buffer_cache();
    Ok(())
}

pub fn floor_minute(at: DateTime<Utc>) -> DateTime<Utc> {
    at.with_second(0)
        .and_then(|value| value.with_nanosecond(0))
        .unwrap_or(at)
}

#[cfg(test)]
mod maintenance_tests;

#[cfg(test)]
mod tests;
