use std::sync::atomic::Ordering;

use rusqlite::{OptionalExtension, params};

use super::UptimeHandle;
use crate::uptime_monitor::Observation;

impl UptimeHandle {
    pub(crate) fn journal_capture_paused(&self) -> bool {
        self.journal_capture_paused.load(Ordering::Relaxed)
    }

    pub(crate) fn set_journal_capture_paused(&self, paused: bool) {
        self.journal_capture_paused.store(paused, Ordering::Relaxed);
    }

    /// Whether the local observer already persisted a scheduled observation or a capture gap
    /// covering the slot. A wall-clock rollback that re-crosses a slot boundary must not probe
    /// the target again or turn an observed slot into a capture gap.
    pub async fn slot_handled(
        &self,
        monitor_id: &str,
        observer_node_id: &str,
        slot_unix_seconds: u64,
    ) -> Result<bool, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let slot = i64::try_from(slot_unix_seconds).unwrap_or(i64::MAX);
        let observed: Option<i64> = runtime
            .connection
            .query_row(
                "SELECT 1 FROM uptime_observations
                 WHERE monitor_id = ?1 AND observer_node_id = ?2
                   AND slot_unix_seconds = ?3 AND ad_hoc = 0
                 LIMIT 1",
                params![monitor_id, observer_node_id, slot],
                |row| row.get(0),
            )
            .optional()?;
        if observed.is_some() {
            return Ok(true);
        }
        let gapped: Option<i64> = runtime
            .connection
            .query_row(
                "SELECT 1 FROM uptime_capture_gaps
                 WHERE monitor_id = ?1 AND observer_node_id = ?2
                   AND start_slot_unix_seconds <= ?3 AND end_slot_unix_seconds >= ?3
                 LIMIT 1",
                params![monitor_id, observer_node_id, slot],
                |row| row.get(0),
            )
            .optional()?;
        Ok(gapped.is_some())
    }

    pub async fn observations(
        &self,
        monitor_id: &str,
        start_unix_seconds: u64,
        end_unix_seconds: u64,
        limit: usize,
    ) -> Result<Vec<Observation>, rusqlite::Error> {
        self.observation_window(
            "SELECT payload FROM uptime_observations
             WHERE monitor_id = ?1
               AND observed_at_unix_seconds >= ?2
               AND observed_at_unix_seconds <= ?3
             ORDER BY observed_at_unix_seconds, id
             LIMIT ?4",
            monitor_id,
            start_unix_seconds,
            end_unix_seconds,
            limit,
        )
        .await
    }

    /// Newest observations first, returned in ascending order. A limited window therefore keeps
    /// the newest rows instead of truncating them when older rows fill the limit.
    pub async fn recent_observations(
        &self,
        monitor_id: &str,
        start_unix_seconds: u64,
        end_unix_seconds: u64,
        limit: usize,
    ) -> Result<Vec<Observation>, rusqlite::Error> {
        let mut observations = self
            .observation_window(
                "SELECT payload FROM uptime_observations
                 WHERE monitor_id = ?1
                   AND observed_at_unix_seconds >= ?2
                   AND observed_at_unix_seconds <= ?3
                 ORDER BY observed_at_unix_seconds DESC, id DESC
                 LIMIT ?4",
                monitor_id,
                start_unix_seconds,
                end_unix_seconds,
                limit,
            )
            .await?;
        observations.reverse();
        Ok(observations)
    }

    async fn observation_window(
        &self,
        sql: &str,
        monitor_id: &str,
        start_unix_seconds: u64,
        end_unix_seconds: u64,
        limit: usize,
    ) -> Result<Vec<Observation>, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let mut statement = runtime.connection.prepare(sql)?;
        statement
            .query_map(
                params![
                    monitor_id,
                    i64::try_from(start_unix_seconds).unwrap_or(i64::MAX),
                    i64::try_from(end_unix_seconds).unwrap_or(i64::MAX),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                |row| {
                    let payload: Vec<u8> = row.get(0)?;
                    serde_json::from_slice(&payload).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Blob,
                            Box::new(error),
                        )
                    })
                },
            )?
            .collect()
    }
}
