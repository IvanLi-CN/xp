use std::path::{Path, PathBuf};
use std::{collections::BTreeMap, fs};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use super::{
    MAX_ALERT_TRANSITIONS, RESOURCE_MINUTE_PAYLOAD_LIMIT, ResourceAlert, ResourceGap,
    ResourcePolicy, ResourceRole, ResourceRollup, ResourceSeriesPoint,
};
use crate::history_buffer::{
    self, RESOURCE_MAX_BYTES, RESOURCE_MAX_ENTRIES, RESOURCE_RETENTION_SECONDS, RESOURCE_STORE,
};

pub(super) struct ResourceStore {
    connection: Option<Connection>,
    data_dir: Option<PathBuf>,
    buffer_entries: u64,
    buffer_bytes: u64,
    buffer_stats: history_buffer::BufferDropStats,
}

impl ResourceStore {
    pub(super) fn open(data_dir: &Path) -> rusqlite::Result<Self> {
        fs::create_dir_all(data_dir)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let mut connection = Connection::open(data_dir.join("resource_metrics.sqlite3"))?;
        crate::sqlite_maintenance::configure_local_sqlite(&connection)?;
        connection.pragma_update(None, "cache_size", -512_i64)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS resource_rollups (\n\
                bucket INTEGER PRIMARY KEY,\n\
                payload TEXT NOT NULL\n\
             );\n\
             CREATE TABLE IF NOT EXISTS resource_policy (\n\
                id INTEGER PRIMARY KEY CHECK (id = 1),\n\
                payload TEXT NOT NULL\n\
             );\n\
             CREATE TABLE IF NOT EXISTS resource_alerts (\n\
                id TEXT PRIMARY KEY,\n\
                payload TEXT NOT NULL,\n\
                opened_at INTEGER NOT NULL\n\
             );\n\
             CREATE TABLE IF NOT EXISTS resource_gaps (\n\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
                payload TEXT NOT NULL\n\
             );\n\
             CREATE INDEX IF NOT EXISTS resource_rollups_bucket\n\
             ON resource_rollups(bucket);\n\
             DROP TABLE IF EXISTS resource_history_pending;\n\
             DROP TABLE IF EXISTS resource_history_gap_pending;",
        )?;
        history_buffer::ensure_stats_table(&connection)?;
        let (buffer_entries, buffer_bytes): (i64, i64) = connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(payload)), 0) FROM resource_rollups",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut buffer_entries = u64::try_from(buffer_entries).unwrap_or(u64::MAX);
        let mut buffer_bytes = u64::try_from(buffer_bytes).unwrap_or(u64::MAX);
        let mut buffer_stats = history_buffer::load_stats(&connection)?;
        let retention_cutoff = Utc::now()
            .timestamp()
            .saturating_sub(RESOURCE_RETENTION_SECONDS as i64);
        let tx = connection.transaction()?;
        enforce_buffer_cap(
            &tx,
            &mut buffer_entries,
            &mut buffer_bytes,
            &mut buffer_stats,
            retention_cutoff,
        )?;
        tx.commit()?;
        Ok(Self {
            connection: Some(connection),
            data_dir: Some(data_dir.to_path_buf()),
            buffer_entries,
            buffer_bytes,
            buffer_stats,
        })
    }

    pub(super) fn memory() -> Self {
        Self {
            connection: None,
            data_dir: None,
            buffer_entries: 0,
            buffer_bytes: 0,
            buffer_stats: history_buffer::BufferDropStats::default(),
        }
    }

    pub(super) fn maintain_sqlite(&self, allow_legacy_compact: bool) {
        if let (Some(connection), Some(data_dir)) = (&self.connection, &self.data_dir) {
            crate::sqlite_maintenance::maintain_local_sqlite(
                connection,
                data_dir,
                crate::sqlite_maintenance::INCREMENTAL_VACUUM_PAGES,
                allow_legacy_compact,
            );
        }
    }

    pub(super) fn is_persistent(&self) -> bool {
        self.connection.is_some()
    }

    pub(super) fn save_rollup(&mut self, rollup: &ResourceRollup) -> rusqlite::Result<()> {
        let mut buffer_entries = self.buffer_entries;
        let mut buffer_bytes = self.buffer_bytes;
        let mut buffer_stats = self.buffer_stats;
        let Some(connection) = self.connection.as_mut() else {
            return Ok(());
        };
        let payload = serde_json::to_string(rollup)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let payload_bytes = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        let tx = connection.transaction()?;
        let previous_len: Option<i64> = tx
            .query_row(
                "SELECT length(payload) FROM resource_rollups WHERE bucket = ?1",
                [rollup.bucket_start_unix_seconds],
                |row| row.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT OR REPLACE INTO resource_rollups (bucket, payload) VALUES (?1, ?2)",
            params![rollup.bucket_start_unix_seconds, payload],
        )?;
        if let Some(previous) = previous_len {
            buffer_bytes = buffer_bytes
                .saturating_sub(u64::try_from(previous).unwrap_or(0))
                .saturating_add(payload_bytes);
        } else {
            buffer_entries = buffer_entries.saturating_add(1);
            buffer_bytes = buffer_bytes.saturating_add(payload_bytes);
        }
        let retention_cutoff = rollup
            .bucket_start_unix_seconds
            .saturating_sub(RESOURCE_RETENTION_SECONDS as i64);
        enforce_buffer_cap(
            &tx,
            &mut buffer_entries,
            &mut buffer_bytes,
            &mut buffer_stats,
            retention_cutoff,
        )?;
        tx.commit()?;
        self.buffer_entries = buffer_entries;
        self.buffer_bytes = buffer_bytes;
        self.buffer_stats = buffer_stats;
        self.maintain_sqlite(true);
        Ok(())
    }

    pub(super) fn buffer_status(&self) -> rusqlite::Result<history_buffer::HistoryBufferStatus> {
        Ok(history_buffer::status(
            RESOURCE_STORE,
            self.buffer_entries,
            self.buffer_bytes,
            RESOURCE_MAX_ENTRIES,
            RESOURCE_MAX_BYTES,
            RESOURCE_RETENTION_SECONDS,
            self.buffer_stats,
        ))
    }

    pub(super) fn history(
        &self,
        metric: &str,
        role: Option<ResourceRole>,
        limit: usize,
        from: Option<i64>,
        to: Option<i64>,
        resolution: &str,
    ) -> rusqlite::Result<Vec<ResourceSeriesPoint>> {
        let Some(connection) = &self.connection else {
            return Ok(Vec::new());
        };
        let bucket_seconds = match resolution {
            "15m" => 15 * 60,
            "1h" => 60 * 60,
            _ => 60,
        };
        let query_limit = limit
            .saturating_mul((bucket_seconds / 60) as usize)
            .clamp(1, 1_500);
        let mut statement = connection.prepare(
            "SELECT payload FROM resource_rollups\n\
             WHERE (?1 IS NULL OR bucket >= ?1)\n\
               AND (?2 IS NULL OR bucket <= ?2)\n\
             ORDER BY bucket ASC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![from, to, query_limit as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let key = role
            .map(|role| format!("{}.{}", role.as_str(), metric))
            .unwrap_or_else(|| format!("domain.{metric}"));
        let mut aggregates = BTreeMap::<i64, HistoryAggregate>::new();
        for row in rows {
            let rollup: ResourceRollup = serde_json::from_str(&row?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            let Some(value) = rollup.values.get(&key) else {
                continue;
            };
            let Some(last) = value.last else {
                continue;
            };
            let bucket =
                rollup.bucket_start_unix_seconds.div_euclid(bucket_seconds) * bucket_seconds;
            let aggregate = aggregates.entry(bucket).or_default();
            aggregate.add(value, last, rollup.capability, rollup.captured_samples);
        }
        let mut points = aggregates
            .into_iter()
            .filter_map(|(bucket, aggregate)| {
                DateTime::<Utc>::from_timestamp(bucket, 0).map(|time| ResourceSeriesPoint {
                    observed_at: time.to_rfc3339(),
                    value: aggregate.mean(),
                    capability: aggregate.capability,
                })
            })
            .collect::<Vec<_>>();
        if points.len() > limit {
            points.drain(..points.len() - limit);
        }
        Ok(points)
    }

    pub(super) fn policy(&self) -> rusqlite::Result<ResourcePolicy> {
        let Some(connection) = &self.connection else {
            return Ok(ResourcePolicy::default());
        };
        let payload: Option<String> = connection
            .query_row(
                "SELECT payload FROM resource_policy WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(payload
            .and_then(|payload| serde_json::from_str(&payload).ok())
            .unwrap_or_default())
    }

    pub(super) fn save_gap(&mut self, gap: &ResourceGap) -> rusqlite::Result<()> {
        let Some(connection) = self.connection.as_mut() else {
            return Ok(());
        };
        let payload = serde_json::to_string(gap)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        if payload.len() > RESOURCE_MINUTE_PAYLOAD_LIMIT {
            return Err(rusqlite::Error::InvalidParameterName(
                "resource_payload_budget_exceeded".to_string(),
            ));
        }
        let tx = connection.transaction()?;
        tx.execute(
            "INSERT INTO resource_gaps (payload) VALUES (?1)",
            params![&payload],
        )?;
        tx.execute(
            "DELETE FROM resource_gaps WHERE id NOT IN (\n\
             SELECT id FROM resource_gaps ORDER BY id DESC LIMIT ?1\n\
             )",
            params![MAX_ALERT_TRANSITIONS as i64],
        )?;
        tx.commit()?;
        self.maintain_sqlite(true);
        Ok(())
    }

    pub(super) fn gaps(&self) -> rusqlite::Result<Vec<ResourceGap>> {
        let Some(connection) = &self.connection else {
            return Ok(Vec::new());
        };
        let mut statement =
            connection.prepare("SELECT payload FROM resource_gaps ORDER BY id ASC LIMIT ?1")?;
        let rows = statement.query_map(params![MAX_ALERT_TRANSITIONS as i64], |row| {
            row.get::<_, String>(0)
        })?;
        Ok(rows
            .filter_map(|row| {
                row.ok()
                    .and_then(|payload| serde_json::from_str::<ResourceGap>(&payload).ok())
            })
            .collect())
    }

    pub(super) fn save_policy(&mut self, policy: &ResourcePolicy) -> rusqlite::Result<()> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        let payload = serde_json::to_string(policy)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        connection.execute(
            "INSERT OR REPLACE INTO resource_policy (id, payload) VALUES (1, ?1)",
            params![payload],
        )?;
        Ok(())
    }

    pub(super) fn alerts(&self) -> rusqlite::Result<Vec<ResourceAlert>> {
        let Some(connection) = &self.connection else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare("SELECT payload FROM resource_alerts ORDER BY opened_at DESC LIMIT ?1")?;
        let rows = statement.query_map(params![MAX_ALERT_TRANSITIONS as i64], |row| {
            row.get::<_, String>(0)
        })?;
        Ok(rows
            .filter_map(|row| {
                row.ok()
                    .and_then(|payload| serde_json::from_str(&payload).ok())
            })
            .collect())
    }

    pub(super) fn save_alert(&mut self, alert: &ResourceAlert) -> rusqlite::Result<()> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        let payload = serde_json::to_string(alert)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        connection.execute(
            "INSERT OR REPLACE INTO resource_alerts (id, payload, opened_at) VALUES (?1, ?2, ?3)",
            params![alert.id, payload, alert.latest_bucket_start_unix_seconds],
        )?;
        connection.execute(
            "DELETE FROM resource_alerts WHERE opened_at < ?1",
            params![
                alert
                    .latest_bucket_start_unix_seconds
                    .saturating_sub(30 * 24 * 60 * 60)
            ],
        )?;
        connection.execute(
            "DELETE FROM resource_alerts WHERE id NOT IN (
                SELECT id FROM resource_alerts ORDER BY opened_at DESC LIMIT ?1
            )",
            params![MAX_ALERT_TRANSITIONS as i64],
        )?;
        Ok(())
    }

    pub(super) fn clear_alert(&mut self, id: &str) -> rusqlite::Result<()> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        connection.execute("DELETE FROM resource_alerts WHERE id = ?1", params![id])?;
        Ok(())
    }
}

#[derive(Default)]
struct HistoryAggregate {
    min: Option<f64>,
    max: Option<f64>,
    sum: f64,
    count: u64,
    last: Option<f64>,
    capability: super::Capability,
}

impl HistoryAggregate {
    fn add(
        &mut self,
        value: &super::RollupValue,
        last: f64,
        rollup_capability: super::Capability,
        captured_samples: u32,
    ) {
        if let Some(min) = value.min {
            self.min = Some(self.min.map_or(min, |current| current.min(min)));
        }
        if let Some(max) = value.max {
            self.max = Some(self.max.map_or(max, |current| current.max(max)));
        }
        if let Some(mean) = value.mean {
            let weight = u64::from(captured_samples.max(1));
            self.sum += mean * weight as f64;
            self.count = self.count.saturating_add(weight);
        }
        self.last = Some(last);
        self.capability = self.capability.max(value.capability).max(rollup_capability);
    }

    fn mean(&self) -> Option<f64> {
        (self.count > 0)
            .then(|| self.sum / self.count as f64)
            .or(self.last)
    }
}

/// Drop the oldest local rollups until the buffer fits both its entry and byte budget.
fn enforce_buffer_cap(
    tx: &rusqlite::Transaction<'_>,
    entries: &mut u64,
    bytes: &mut u64,
    stats: &mut history_buffer::BufferDropStats,
    retention_cutoff: i64,
) -> rusqlite::Result<()> {
    let mut dropped_entries = 0_u64;
    let mut dropped_bytes = 0_u64;
    let expired = {
        let mut statement = tx.prepare(
            "SELECT bucket, length(payload) FROM resource_rollups
             WHERE bucket < ?1 ORDER BY bucket ASC",
        )?;
        statement
            .query_map([retention_cutoff], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    for (bucket, victim_bytes) in expired {
        tx.execute("DELETE FROM resource_rollups WHERE bucket = ?1", [bucket])?;
        let removed_bytes = u64::try_from(victim_bytes).unwrap_or(0);
        *entries = entries.saturating_sub(1);
        *bytes = bytes.saturating_sub(removed_bytes);
        dropped_entries = dropped_entries.saturating_add(1);
        dropped_bytes = dropped_bytes.saturating_add(removed_bytes);
    }
    loop {
        if *entries <= RESOURCE_MAX_ENTRIES && *bytes <= RESOURCE_MAX_BYTES {
            break;
        }
        let entry_excess = (*entries).saturating_sub(RESOURCE_MAX_ENTRIES);
        let batch = if *bytes <= RESOURCE_MAX_BYTES && entry_excess > 0 {
            entry_excess.min(64)
        } else {
            64
        };
        let victims = {
            let mut statement = tx.prepare(
                "SELECT bucket, length(payload) FROM resource_rollups
                 ORDER BY bucket ASC LIMIT ?1",
            )?;
            statement
                .query_map([batch], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        if victims.is_empty() {
            break;
        }
        for (bucket, victim_bytes) in &victims {
            tx.execute("DELETE FROM resource_rollups WHERE bucket = ?1", [bucket])?;
            let removed_bytes = u64::try_from(*victim_bytes).unwrap_or(0);
            *entries = entries.saturating_sub(1);
            *bytes = bytes.saturating_sub(removed_bytes);
            dropped_entries = dropped_entries.saturating_add(1);
            dropped_bytes = dropped_bytes.saturating_add(removed_bytes);
        }
    }
    if dropped_entries > 0 || dropped_bytes > 0 {
        let now = history_buffer::current_unix_seconds();
        history_buffer::record_drop(tx, dropped_entries, dropped_bytes, now)?;
        history_buffer::apply_drop_stats(stats, dropped_entries, dropped_bytes, now);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource_monitoring::{Capability, RollupValue};

    #[test]
    fn sqlite_migration_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let store = ResourceStore::open(directory.path()).unwrap();
        assert_eq!(
            store
                .connection
                .as_ref()
                .unwrap()
                .query_row("PRAGMA cache_size", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            -512
        );
        let _ = ResourceStore::open(directory.path()).unwrap();
        assert!(directory.path().join("resource_metrics.sqlite3").exists());
    }

    #[test]
    fn obsolete_delivery_queue_tables_are_dropped_on_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resource_metrics.sqlite3");
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE resource_history_pending (\n\
                     bucket INTEGER PRIMARY KEY, payload TEXT);\n\
                     CREATE TABLE resource_history_gap_pending (\n\
                     id INTEGER PRIMARY KEY, payload TEXT);",
                )
                .unwrap();
        }
        let store = ResourceStore::open(directory.path()).unwrap();
        for table in ["resource_history_pending", "resource_history_gap_pending"] {
            let exists: i64 = store
                .connection
                .as_ref()
                .unwrap()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 0, "{table} must be removed");
        }
    }

    #[test]
    fn rollup_store_reports_buffer_status_and_saves_gaps() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = ResourceStore::open(directory.path()).unwrap();
        let rollup = ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            bucket_start_unix_seconds: 60,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: [(
                "domain.cpu_busy_percent".to_string(),
                RollupValue {
                    min: Some(10.0),
                    mean: Some(20.0),
                    max: Some(30.0),
                    last: Some(25.0),
                    counter_delta: None,
                    capability: Capability::Supported,
                },
            )]
            .into_iter()
            .collect(),
        };
        store.save_rollup(&rollup).unwrap();
        let status = store.buffer_status().unwrap();
        assert_eq!(status.store, RESOURCE_STORE);
        assert_eq!(status.entries, 1);
        assert!(status.bytes > 0);
        assert_eq!(status.capacity_entries, RESOURCE_MAX_ENTRIES);
        assert_eq!(status.capacity_bytes, RESOURCE_MAX_BYTES);
        let gap = ResourceGap {
            from_bucket_start_unix_seconds: 120,
            to_bucket_start_unix_seconds: 180,
            reason_code: "repository_unavailable".to_string(),
        };
        store.save_gap(&gap).unwrap();
        assert_eq!(store.gaps().unwrap().len(), 1);
        let tables: Vec<String> = store
            .connection
            .as_ref()
            .unwrap()
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'resource_%'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(!tables.iter().any(|name| name.contains("samples")));
    }

    #[test]
    fn history_groups_minute_rollups_at_requested_resolution() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = ResourceStore::open(directory.path()).unwrap();
        for (bucket, value) in [(0_i64, 10.0), (60, 20.0), (900, 40.0)] {
            let rollup = ResourceRollup {
                node_id: xp_test_fixtures::primary_node_id().to_owned(),
                bucket_start_unix_seconds: bucket,
                expected_samples: 4,
                captured_samples: 4,
                capability: Capability::Supported,
                values: [(
                    "domain.cpu_busy_percent".to_string(),
                    RollupValue {
                        min: Some(value - 1.0),
                        mean: Some(value),
                        max: Some(value + 1.0),
                        last: Some(value),
                        counter_delta: None,
                        capability: Capability::Supported,
                    },
                )]
                .into_iter()
                .collect(),
            };
            store.save_rollup(&rollup).unwrap();
        }
        let points = store
            .history("cpu_busy_percent", None, 10, None, None, "15m")
            .unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].value, Some(15.0));
        assert_eq!(points[1].value, Some(40.0));
    }
    #[test]
    fn saturated_buffer_drops_oldest_and_keeps_newest() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = ResourceStore::open(directory.path()).unwrap();
        let make_rollup = |bucket: i64| ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            bucket_start_unix_seconds: bucket,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: [(
                "domain.cpu_busy_percent".to_string(),
                RollupValue {
                    min: Some(1.0),
                    mean: Some(2.0),
                    max: Some(3.0),
                    last: Some(2.0),
                    counter_delta: None,
                    capability: Capability::Supported,
                },
            )]
            .into_iter()
            .collect(),
        };
        let total = RESOURCE_MAX_ENTRIES as i64 + 5;
        let before = history_buffer::current_unix_seconds();
        for bucket in 0..total {
            store
                .save_rollup(&make_rollup(bucket * 60))
                .expect("a full buffer must not reject the write");
        }
        let status = store.buffer_status().unwrap();
        assert_eq!(status.entries, RESOURCE_MAX_ENTRIES);
        assert_eq!(status.dropped_oldest_total, 5);
        assert!(status.dropped_oldest_bytes_total > 0);
        assert!(status.last_drop_timestamp_seconds.unwrap() >= before);
        let newest: i64 = store
            .connection
            .as_ref()
            .unwrap()
            .query_row("SELECT MAX(bucket) FROM resource_rollups", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            newest,
            (total - 1) * 60,
            "the newest bucket must survive shedding"
        );
        let oldest: i64 = store
            .connection
            .as_ref()
            .unwrap()
            .query_row("SELECT MIN(bucket) FROM resource_rollups", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(oldest > 0, "the oldest buckets must be the ones dropped");
    }

    #[test]
    fn rollups_older_than_retention_window_are_pruned_on_write() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = ResourceStore::open(directory.path()).unwrap();
        let make_rollup = |bucket: i64| ResourceRollup {
            node_id: xp_test_fixtures::primary_node_id().to_owned(),
            bucket_start_unix_seconds: bucket,
            expected_samples: 4,
            captured_samples: 4,
            capability: Capability::Supported,
            values: [(
                "domain.cpu_busy_percent".to_string(),
                RollupValue {
                    min: Some(1.0),
                    mean: Some(2.0),
                    max: Some(3.0),
                    last: Some(2.0),
                    counter_delta: None,
                    capability: Capability::Supported,
                },
            )]
            .into_iter()
            .collect(),
        };
        let base = 1_000_000_i64;
        for bucket in [base, base + 60, base + 86_400] {
            store.save_rollup(&make_rollup(bucket)).unwrap();
        }
        assert_eq!(store.buffer_status().unwrap().entries, 3);
        store.save_rollup(&make_rollup(base + 86_460)).unwrap();
        let status = store.buffer_status().unwrap();
        assert_eq!(status.entries, 3);
        assert_eq!(status.dropped_oldest_total, 1);
        let oldest: i64 = store
            .connection
            .as_ref()
            .unwrap()
            .query_row("SELECT MIN(bucket) FROM resource_rollups", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(oldest, base + 60);
    }

    #[test]
    fn stale_rollups_are_pruned_on_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resource_metrics.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE resource_rollups (
                    bucket INTEGER PRIMARY KEY,
                    payload TEXT NOT NULL
                );",
            )
            .unwrap();
        let stale = Utc::now().timestamp() - 2 * RESOURCE_RETENTION_SECONDS as i64;
        connection
            .execute(
                "INSERT INTO resource_rollups (bucket, payload) VALUES (?1, '{}')",
                [stale],
            )
            .unwrap();
        drop(connection);

        let store = ResourceStore::open(directory.path()).unwrap();
        let status = store.buffer_status().unwrap();
        assert_eq!(status.entries, 0);
        assert_eq!(status.dropped_oldest_total, 1);
    }

    #[test]
    fn resource_store_uses_incremental_vacuum_and_converts_legacy() {
        let fresh = tempfile::tempdir().unwrap();
        let store = ResourceStore::open(fresh.path()).unwrap();
        let conn = store.connection.as_ref().unwrap();
        assert_eq!(
            conn.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row("PRAGMA journal_size_limit", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1024 * 1024
        );
        drop(store);

        let legacy = tempfile::tempdir().unwrap();
        let path = legacy.path().join("resource_metrics.sqlite3");
        let base = Utc::now().timestamp().div_euclid(60) * 60 - 3_600;
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE resource_rollups (
                bucket INTEGER PRIMARY KEY,
                payload TEXT NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO resource_rollups (bucket, payload) VALUES (?1, '{\"keep\":true}')",
            [base],
        )
        .unwrap();
        drop(conn);

        let mut reopened = ResourceStore::open(legacy.path()).unwrap();
        assert_eq!(
            reopened
                .connection
                .as_ref()
                .unwrap()
                .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        // Generate freelist pages and convert on the first rollup write, preserving the base.
        let buckets: Vec<i64> = (1..=40).map(|i| base + i * 60).collect();
        for &bucket in &buckets {
            let mut values = std::collections::BTreeMap::new();
            values.insert(
                "domain.cpu_busy_percent".to_string(),
                RollupValue {
                    min: Some(1.0),
                    mean: Some(2.0),
                    max: Some(3.0),
                    last: Some(2.0),
                    counter_delta: None,
                    capability: Capability::Supported,
                },
            );
            reopened
                .save_rollup(&ResourceRollup {
                    node_id: xp_test_fixtures::primary_node_id().to_owned(),
                    bucket_start_unix_seconds: bucket,
                    expected_samples: 4,
                    captured_samples: 4,
                    capability: Capability::Supported,
                    values,
                })
                .unwrap();
        }
        let reopened_conn = reopened.connection.as_ref().unwrap();
        assert_eq!(
            reopened_conn
                .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        let preserved: String = reopened_conn
            .query_row(
                "SELECT payload FROM resource_rollups WHERE bucket = ?1",
                [base],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, "{\"keep\":true}");
        reopened
            .connection
            .as_ref()
            .unwrap()
            .execute_batch(
                "CREATE TABLE scratch(payload BLOB NOT NULL);
                 INSERT INTO scratch VALUES(zeroblob(1048576));
                 DROP TABLE scratch;",
            )
            .unwrap();
        let free_before: i64 = reopened
            .connection
            .as_ref()
            .unwrap()
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert!(free_before > 0);
        reopened.maintain_sqlite(false);
        let free_after: i64 = reopened
            .connection
            .as_ref()
            .unwrap()
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert!(
            free_after > 0 && free_after < free_before,
            "expected bounded freelist drop: before={free_before}, after={free_after}"
        );
        assert!(
            free_before - free_after <= 64,
            "expected bounded reclaim <= 64: before={free_before}, after={free_after}"
        );
    }
}
