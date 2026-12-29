use rusqlite::{OptionalExtension, Row, params};

use crate::{
    id::new_ulid_string,
    uptime_monitor::{ExpectedSlotRange, ServiceMonitor, normalized_observer_set},
};

use super::{MAX_PENDING_CAPTURE_GAPS, UptimeHandle, UptimeRuntime};

#[derive(Debug, Clone)]
pub struct PendingCaptureGap {
    pub id: String,
    pub monitor_id: String,
    pub revision: u64,
    pub observer_node_id: String,
    pub range: ExpectedSlotRange,
}

impl UptimeHandle {
    /// Records that a scheduled local observer could not execute a slot. The row coalesces
    /// contiguous slots before delivery, so a prolonged capture suspension remains bounded.
    pub async fn record_capture_gap(
        &self,
        monitor: &ServiceMonitor,
        observer_node_id: String,
        observer_set_node_ids: Vec<String>,
        slot_unix_seconds: u64,
    ) -> Result<bool, rusqlite::Error> {
        let observer_set_node_ids = normalized_observer_set(&observer_set_node_ids)
            .unwrap_or_else(|| vec![observer_node_id.clone()]);
        let observer_set_node_ids_json = serde_json::to_vec(&observer_set_node_ids)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let mut runtime = self.inner.lock().await;
        runtime.refresh_capture_state()?;
        let interval_seconds = i64::from(monitor.interval_seconds);
        let revision = i64::try_from(monitor.revision).unwrap_or(i64::MAX);
        let slot = i64::try_from(slot_unix_seconds).unwrap_or(i64::MAX);
        let previous_end = slot.saturating_sub(interval_seconds);
        let next_start = slot.saturating_add(interval_seconds);
        let coalesced = {
            let transaction = runtime.connection.transaction()?;
            // A slot that already has a scheduled observation from this observer is settled; a
            // late or duplicate gap report (for example a second task after a wall-clock
            // rollback) must not turn it into a capture gap.
            let observed: Option<i64> = transaction
                .query_row(
                    "SELECT 1 FROM uptime_observations
                     WHERE monitor_id = ?1 AND observer_node_id = ?2
                       AND slot_unix_seconds = ?3 AND ad_hoc = 0
                     LIMIT 1",
                    params![monitor.monitor_id, observer_node_id, slot],
                    |row| row.get(0),
                )
                .optional()?;
            if observed.is_some() {
                transaction.commit()?;
                return Ok(true);
            }
            // A slot already covered by a pending, claimed or enqueued range is a duplicate
            // report. Claimed ranges are frozen for the in-flight delivery batch, so a delayed
            // gap that falls inside one must not create a second overlapping range.
            let covered: Option<i64> = transaction
                .query_row(
                    "SELECT 1 FROM uptime_capture_gaps INDEXED BY uptime_capture_gaps_coalesce
                     WHERE monitor_id = ?1 AND revision = ?2 AND observer_node_id = ?3
                       AND interval_seconds = ?4 AND observer_set_node_ids_json = ?5
                       AND start_slot_unix_seconds <= ?6 AND end_slot_unix_seconds >= ?6
                     LIMIT 1",
                    params![
                        monitor.monitor_id,
                        revision,
                        observer_node_id,
                        interval_seconds,
                        observer_set_node_ids_json,
                        slot,
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if covered.is_some() {
                transaction.commit()?;
                return Ok(true);
            }
            let previous_id: Option<String> = transaction
                .query_row(
                    "SELECT id FROM uptime_capture_gaps
                     WHERE monitor_id = ?1 AND revision = ?2 AND observer_node_id = ?3
                       AND interval_seconds = ?4 AND observer_set_node_ids_json = ?5
                       AND enqueued = 0 AND end_slot_unix_seconds = ?6
                     ORDER BY id DESC LIMIT 1",
                    params![
                        monitor.monitor_id,
                        revision,
                        observer_node_id,
                        interval_seconds,
                        observer_set_node_ids_json,
                        previous_end,
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            let next_id: Option<String> = transaction
                .query_row(
                    "SELECT id FROM uptime_capture_gaps
                     WHERE monitor_id = ?1 AND revision = ?2 AND observer_node_id = ?3
                       AND interval_seconds = ?4 AND observer_set_node_ids_json = ?5
                       AND enqueued = 0 AND start_slot_unix_seconds = ?6
                     ORDER BY id ASC LIMIT 1",
                    params![
                        monitor.monitor_id,
                        revision,
                        observer_node_id,
                        interval_seconds,
                        observer_set_node_ids_json,
                        next_start,
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            let coalesced =
                match (previous_id, next_id) {
                    (Some(previous), Some(next)) => {
                        // A delayed boundary gap can arrive after the following slot's gap row
                        // already exists; fold the middle slot into a single range instead of
                        // leaving two adjacent rows.
                        let next_end: i64 = transaction.query_row(
                            "SELECT end_slot_unix_seconds FROM uptime_capture_gaps WHERE id = ?1",
                            [&next],
                            |row| row.get(0),
                        )?;
                        transaction.execute(
                        "UPDATE uptime_capture_gaps SET end_slot_unix_seconds = ?2 WHERE id = ?1",
                        params![previous, next_end],
                    )?;
                        transaction
                            .execute("DELETE FROM uptime_capture_gaps WHERE id = ?1", [&next])?;
                        true
                    }
                    (Some(previous), None) => transaction.execute(
                        "UPDATE uptime_capture_gaps SET end_slot_unix_seconds = ?2 WHERE id = ?1",
                        params![previous, slot],
                    )? == 1,
                    (None, Some(next)) => transaction.execute(
                        "UPDATE uptime_capture_gaps SET start_slot_unix_seconds = ?2 WHERE id = ?1",
                        params![next, slot],
                    )? == 1,
                    (None, None) => false,
                };
            transaction.commit()?;
            coalesced
        };
        if coalesced {
            return Ok(true);
        }
        if runtime.capture_gaps_suspended
            || runtime.pending_capture_gap_count()? >= MAX_PENDING_CAPTURE_GAPS
        {
            runtime.capture_gaps_suspended = true;
            return Ok(false);
        }
        runtime.connection.execute(
            "INSERT INTO uptime_capture_gaps
             (id, monitor_id, revision, observer_node_id, interval_seconds,
              observer_set_node_ids_json, start_slot_unix_seconds, end_slot_unix_seconds)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                new_ulid_string(),
                monitor.monitor_id,
                revision,
                observer_node_id,
                interval_seconds,
                observer_set_node_ids_json,
                i64::try_from(slot_unix_seconds).unwrap_or(i64::MAX),
                i64::try_from(slot_unix_seconds).unwrap_or(i64::MAX),
            ],
        )?;
        runtime.refresh_capture_state()?;
        Ok(true)
    }

    /// Selects pending gap rows for one delivery batch and marks them claimed
    /// (`enqueued = 2`) in the same transaction, so coalescing cannot mutate or delete a row
    /// whose range is already being serialized into a segment.
    pub async fn claim_pending_capture_gaps(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingCaptureGap>, rusqlite::Error> {
        let mut runtime = self.inner.lock().await;
        let transaction = runtime.connection.transaction()?;
        let rows = {
            let mut statement = transaction.prepare(
                "SELECT id, monitor_id, revision, observer_node_id, interval_seconds,
                        observer_set_node_ids_json, start_slot_unix_seconds, end_slot_unix_seconds
                 FROM uptime_capture_gaps WHERE enqueued = 0
                 ORDER BY end_slot_unix_seconds, id LIMIT ?1",
            )?;
            statement
                .query_map(
                    [i64::try_from(limit).unwrap_or(i64::MAX)],
                    capture_gap_from_row,
                )?
                .collect::<Result<Vec<_>, _>>()?
        };
        for row in &rows {
            transaction.execute(
                "UPDATE uptime_capture_gaps SET enqueued = 2 WHERE id = ?1 AND enqueued = 0",
                [&row.id],
            )?;
        }
        transaction.commit()?;
        Ok(rows)
    }

    pub async fn pending_capture_gaps(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingCaptureGap>, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let mut statement = runtime.connection.prepare(
            "SELECT id, monitor_id, revision, observer_node_id, interval_seconds,
                    observer_set_node_ids_json, start_slot_unix_seconds, end_slot_unix_seconds
             FROM uptime_capture_gaps WHERE enqueued = 0
             ORDER BY end_slot_unix_seconds, id LIMIT ?1",
        )?;
        statement
            .query_map(
                [i64::try_from(limit).unwrap_or(i64::MAX)],
                capture_gap_from_row,
            )?
            .collect()
    }

    pub async fn capture_gaps(
        &self,
        monitor_id: &str,
        start_unix_seconds: u64,
        end_unix_seconds: u64,
        limit: usize,
    ) -> Result<Vec<PendingCaptureGap>, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let mut statement = runtime.connection.prepare(
            "SELECT id, monitor_id, revision, observer_node_id, interval_seconds,
                    observer_set_node_ids_json, start_slot_unix_seconds, end_slot_unix_seconds
             FROM uptime_capture_gaps
             WHERE monitor_id = ?1
               AND end_slot_unix_seconds >= ?2
               AND start_slot_unix_seconds <= ?3
             ORDER BY end_slot_unix_seconds, id LIMIT ?4",
        )?;
        statement
            .query_map(
                params![
                    monitor_id,
                    i64::try_from(start_unix_seconds).unwrap_or(i64::MAX),
                    i64::try_from(end_unix_seconds).unwrap_or(i64::MAX),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                capture_gap_from_row,
            )?
            .collect()
    }

    pub async fn mark_capture_gaps_enqueued(&self, ids: &[String]) -> Result<(), rusqlite::Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut runtime = self.inner.lock().await;
        let transaction = runtime.connection.transaction()?;
        for id in ids {
            transaction.execute(
                "UPDATE uptime_capture_gaps SET enqueued = 1 WHERE id = ?1 AND enqueued = 2",
                [id],
            )?;
        }
        transaction.commit()
    }

    /// Returns claimed rows to pending when their delivery batch was not queued.
    pub async fn release_capture_gaps(&self, ids: &[String]) -> Result<(), rusqlite::Error> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut runtime = self.inner.lock().await;
        let transaction = runtime.connection.transaction()?;
        for id in ids {
            transaction.execute(
                "UPDATE uptime_capture_gaps SET enqueued = 0 WHERE id = ?1 AND enqueued = 2",
                [id],
            )?;
        }
        transaction.commit()
    }
}

fn capture_gap_from_row(row: &Row<'_>) -> Result<PendingCaptureGap, rusqlite::Error> {
    let observer_set_node_ids_json: Vec<u8> = row.get(5)?;
    let observer_set_node_ids =
        serde_json::from_slice(&observer_set_node_ids_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Blob,
                Box::new(error),
            )
        })?;
    Ok(PendingCaptureGap {
        id: row.get(0)?,
        monitor_id: row.get(1)?,
        revision: u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default(),
        observer_node_id: row.get(3)?,
        range: ExpectedSlotRange {
            interval_seconds: u32::try_from(row.get::<_, i64>(4)?).unwrap_or_default(),
            observer_set_node_ids,
            start_slot_unix_seconds: u64::try_from(row.get::<_, i64>(6)?).unwrap_or_default(),
            end_slot_unix_seconds: u64::try_from(row.get::<_, i64>(7)?).unwrap_or_default(),
        },
    })
}

impl UptimeRuntime {
    pub(super) fn pending_capture_gap_count(&self) -> Result<u64, rusqlite::Error> {
        self.connection.query_row(
            "SELECT COUNT(*) FROM uptime_capture_gaps WHERE enqueued IN (0, 2)",
            [],
            |row| row.get::<_, u64>(0),
        )
    }
}
