use crate::history_sync::SignedSegment;
use crate::state::history_repository::identity::RepositoryNodeIdentity;
use serde::{Deserialize, Serialize};

use super::*;

#[path = "source_journal_write.rs"]
mod source_journal_write;

#[path = "source_journal_discard.rs"]
mod source_journal_discard;

#[path = "source_journal_exact.rs"]
mod source_journal_exact;

#[path = "source_journal_stream_heads.rs"]
mod source_journal_stream_heads;

#[cfg(test)]
#[path = "tests/source_journal_exact_tests.rs"]
mod source_journal_exact_tests;

const SOURCE_DELIVERY_JOURNAL_REPAIR_PAGE_SIZE: i64 = 256;
pub(crate) const SOURCE_DELIVERY_JOURNAL_REPAIR_PAGES_PER_CYCLE: usize = 16;
pub(crate) const SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS: usize = 20_000;
pub(crate) const SOURCE_DELIVERY_JOURNAL_MAX_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const SOURCE_DELIVERY_LOW_SPACE_GUARD_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const SOURCE_DELIVERY_JOURNAL_PAGE_MAX_SEGMENTS: usize = 256;
pub(crate) const SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES: usize = 1024 * 1024;
pub(crate) const SOURCE_DELIVERY_JOURNAL_SUSPEND_PERCENT: i64 = 80;
pub(crate) const SOURCE_DELIVERY_JOURNAL_RESUME_PERCENT: i64 = 60;

pub(super) fn ensure_source_delivery_journal_columns(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction().map_err(sqlite_error)?;
    let columns = {
        let mut statement = transaction
            .prepare("PRAGMA table_info(source_delivery_journal)")
            .map_err(sqlite_error)?;
        statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(sqlite_error)?
            .collect::<std::result::Result<std::collections::BTreeSet<_>, _>>()
            .map_err(sqlite_error)?
    };
    let journal_order_columns_missing = ["source_node_id", "source_epoch", "first_sequence"]
        .iter()
        .any(|name| !columns.contains(*name));
    for (name, definition) in [
        ("source_node_id", "TEXT NOT NULL DEFAULT ''"),
        ("source_epoch", "INTEGER NOT NULL DEFAULT 0"),
        ("first_sequence", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !columns.contains(name) {
            transaction
                .execute(
                    &format!("ALTER TABLE source_delivery_journal ADD COLUMN {name} {definition}"),
                    [],
                )
                .map_err(sqlite_error)?;
        }
    }
    transaction
        .execute_batch(
            "CREATE INDEX IF NOT EXISTS source_delivery_journal_cursor_order
               ON source_delivery_journal
                  (stream, source_node_id, source_epoch, first_sequence, created_at, id);",
        )
        .map_err(sqlite_error)?;
    transaction
        .execute_batch(
            "CREATE INDEX IF NOT EXISTS source_delivery_journal_delivery_order
               ON source_delivery_journal
                  ((stream = 'tombstone') DESC, source_node_id, source_epoch, stream,
                   first_sequence, created_at, id);
             CREATE TABLE IF NOT EXISTS source_delivery_journal_state (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 pending_segments INTEGER NOT NULL,
                 pending_bytes INTEGER NOT NULL,
                 epoch_high_water INTEGER NOT NULL,
                 last_acknowledged_at INTEGER,
                 last_delivery_path TEXT,
                 order_repair_cursor_id TEXT,
                 order_repair_completed INTEGER NOT NULL DEFAULT 0,
                 capacity_suspended INTEGER NOT NULL DEFAULT 0,
                 replay_stream_cursor TEXT,
                 stream_counts_initialized INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS source_delivery_journal_stream_state (
                 stream TEXT PRIMARY KEY NOT NULL,
                 pending_segments INTEGER NOT NULL
             );",
        )
        .map_err(sqlite_error)?;
    let state_columns = {
        let mut state_statement = transaction
            .prepare("PRAGMA table_info(source_delivery_journal_state)")
            .map_err(sqlite_error)?;
        state_statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(sqlite_error)?
            .collect::<std::result::Result<std::collections::BTreeSet<_>, _>>()
            .map_err(sqlite_error)?
    };
    let state_order_columns_missing = ["order_repair_cursor_id", "order_repair_completed"]
        .iter()
        .any(|name| !state_columns.contains(*name));
    let state_capacity_column_missing = !state_columns.contains("capacity_suspended");
    let stream_counts_column_missing = !state_columns.contains("stream_counts_initialized");
    for (name, definition) in [
        ("order_repair_cursor_id", "TEXT"),
        ("order_repair_completed", "INTEGER NOT NULL DEFAULT 0"),
        ("capacity_suspended", "INTEGER NOT NULL DEFAULT 0"),
        ("replay_stream_cursor", "TEXT"),
        ("stream_counts_initialized", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !state_columns.contains(name) {
            transaction
                .execute(
                    &format!(
                        "ALTER TABLE source_delivery_journal_state ADD COLUMN {name} {definition}"
                    ),
                    [],
                )
                .map_err(sqlite_error)?;
        }
    }
    let state_row_exists = transaction
        .query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM source_delivery_journal_state WHERE singleton = 1
             )",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(sqlite_error)?
        != 0;
    if !state_row_exists {
        transaction
            .execute(
                "INSERT INTO source_delivery_journal_state
                     (singleton, pending_segments, pending_bytes, epoch_high_water,
                     order_repair_cursor_id, order_repair_completed, capacity_suspended)
                 SELECT 1, COUNT(*), COALESCE(SUM(length(wire)), 0), COALESCE(MAX(source_epoch), 0),
                        NULL,
                        CASE WHEN COALESCE(
                            SUM(CASE WHEN source_node_id = '' THEN 1 ELSE 0 END), 0
                        ) > 0 THEN 0 ELSE 1 END,
                        CASE WHEN COUNT(*) * 100 >= ?1 * ?3
                                  OR COALESCE(SUM(length(wire)), 0) * 100 >= ?2 * ?3
                             THEN 1 ELSE 0 END
                 FROM source_delivery_journal",
                rusqlite::params![
                    SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS as i64,
                    SOURCE_DELIVERY_JOURNAL_MAX_BYTES as i64,
                    SOURCE_DELIVERY_JOURNAL_SUSPEND_PERCENT,
                ],
            )
            .map_err(sqlite_error)?;
    }
    if state_capacity_column_missing {
        transaction
            .execute(
                "UPDATE source_delivery_journal_state
                 SET capacity_suspended = CASE
                     WHEN pending_segments * 100 >= ?1 * ?3
                       OR pending_bytes * 100 >= ?2 * ?3 THEN 1 ELSE 0 END
                 WHERE singleton = 1",
                rusqlite::params![
                    SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS as i64,
                    SOURCE_DELIVERY_JOURNAL_MAX_BYTES as i64,
                    SOURCE_DELIVERY_JOURNAL_SUSPEND_PERCENT,
                ],
            )
            .map_err(sqlite_error)?;
    }
    let stream_counts_initialized = transaction
        .query_row(
            "SELECT stream_counts_initialized
             FROM source_delivery_journal_state
             WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(sqlite_error)?
        != 0;
    if stream_counts_column_missing || !stream_counts_initialized {
        transaction
            .execute("DELETE FROM source_delivery_journal_stream_state", [])
            .map_err(sqlite_error)?;
        transaction
            .execute(
                "INSERT INTO source_delivery_journal_stream_state (stream, pending_segments)
                 SELECT stream, COUNT(*)
                 FROM source_delivery_journal
                 GROUP BY stream",
                [],
            )
            .map_err(sqlite_error)?;
        transaction
            .execute(
                "UPDATE source_delivery_journal_state
                 SET stream_counts_initialized = 1
                 WHERE singleton = 1",
                [],
            )
            .map_err(sqlite_error)?;
    }
    // Only classify legacy rows while introducing the state marker. Once the marker is present,
    // its durable value is authoritative and startup remains a constant-cost schema check. A
    // newly inserted state row already receives the classification from the aggregate above.
    if state_order_columns_missing || journal_order_columns_missing {
        let legacy_rows_exist = if journal_order_columns_missing {
            transaction
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM source_delivery_journal)",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(sqlite_error)?
        } else {
            transaction
                .query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM source_delivery_journal WHERE source_node_id = ''
                     )",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(sqlite_error)?
        } != 0;
        transaction
            .execute(
                "UPDATE source_delivery_journal_state
                 SET order_repair_cursor_id = CASE
                         WHEN ?1 != 0 THEN NULL ELSE order_repair_cursor_id END,
                     order_repair_completed = CASE WHEN ?1 != 0 THEN 0 ELSE 1 END
                 WHERE singleton = 1",
                [if legacy_rows_exist { 1_i64 } else { 0_i64 }],
            )
            .map_err(sqlite_error)?;
    }
    transaction.commit().map_err(sqlite_error)
}

/// A signed source segment that has not yet been acknowledged by every required repository.
/// The payload is kept in SQLite so a control snapshot cannot grow with a delivery outage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SourceDeliveryJournalRow {
    pub(crate) id: String,
    pub(crate) stream: String,
    pub(crate) closed_at_unix_seconds: u64,
    pub(crate) identity: RepositoryNodeIdentity,
    pub(crate) wire: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct SourceDeliveryJournalSummary {
    pub(crate) pending_segments: usize,
    pub(crate) pending_bytes: u64,
    pub(crate) oldest: Option<SourceDeliveryJournalOldest>,
    pub(crate) last_acknowledged_at: Option<u64>,
    pub(crate) last_delivery_path: Option<String>,
    pub(crate) order_repairing: bool,
    pub(crate) capacity_suspended: bool,
}

/// The pending head only needs its age and cursor. The signed wire and node identity are not
/// needed here; reading the multi-megabyte wire column on every status probe was pure IO
/// amplification.
#[derive(Debug, Clone)]
pub(crate) struct SourceDeliveryJournalOldest {
    /// Retained for callers and tests that identify the exact pending head.
    #[allow(dead_code)]
    pub(crate) id: String,
    pub(crate) closed_at_unix_seconds: u64,
    pub(crate) cursor: Option<String>,
}

#[derive(Debug)]
pub(crate) enum SourceDeliveryJournalPage {
    Ready(Vec<SourceDeliveryJournalRow>),
    Repairing,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct SourceDeliveryJournalRepairProgress {
    pub(crate) processed: usize,
    pub(crate) completed: bool,
}

impl HistoryStorage {
    pub(crate) fn append_source_delivery_journal_and_control(
        &self,
        rows: &[SourceDeliveryJournalRow],
        control_payload: &[u8],
        target_repository_ids: &[String],
    ) -> Result<()> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Err(HistoryStorageError(
                "source delivery journal requires SQLite".to_owned(),
            ));
        };
        let transaction = connection.transaction().map_err(sqlite_error)?;
        if let Err(error) = source_journal_write::insert_journal_rows(
            &transaction,
            rows,
            true,
            target_repository_ids,
        ) {
            if error.0 == "source delivery journal capacity guard" {
                drop(transaction);
                mark_capacity_suspended(connection)?;
            }
            return Err(error);
        }
        write_snapshot(&transaction, REPOSITORY_REPLICA_KEY, control_payload)?;
        transaction.commit().map_err(sqlite_error)?;
        // The journal mutation is durable once the transaction commits. Maintenance is bounded
        // housekeeping; a failure must not make callers roll back their in-memory snapshot and
        // recapture rows that were already committed.
        finish_post_commit_maintenance(maintain_sqlite(connection));
        Ok(())
    }

    pub(crate) fn append_source_delivery_journal(
        &self,
        rows: &[SourceDeliveryJournalRow],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Err(HistoryStorageError(
                "source delivery journal requires SQLite".to_owned(),
            ));
        };
        let transaction = connection.transaction().map_err(sqlite_error)?;
        if let Err(error) = source_journal_write::insert_journal_rows(&transaction, rows, true, &[])
        {
            if error.0 == "source delivery journal capacity guard" {
                drop(transaction);
                mark_capacity_suspended(connection)?;
            }
            return Err(error);
        }
        transaction.commit().map_err(sqlite_error)?;
        finish_post_commit_maintenance(maintain_sqlite(connection));
        Ok(())
    }

    pub(crate) fn restore_source_delivery_journal(
        &self,
        rows: &[SourceDeliveryJournalRow],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Err(HistoryStorageError(
                "source delivery journal requires SQLite".to_owned(),
            ));
        };
        let transaction = connection.transaction().map_err(sqlite_error)?;
        if let Err(error) =
            source_journal_write::insert_journal_rows(&transaction, rows, false, &[])
        {
            if error.0 == "source delivery journal capacity guard" {
                drop(transaction);
                mark_capacity_suspended(connection)?;
            }
            return Err(error);
        }
        transaction.commit().map_err(sqlite_error)?;
        finish_post_commit_maintenance(maintain_sqlite(connection));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn source_delivery_journal(&self) -> Result<Vec<SourceDeliveryJournalRow>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(Vec::new());
        };
        let order_repair_completed = connection
            .query_row(
                "SELECT order_repair_completed
                 FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(sqlite_error)?;
        if order_repair_completed == 0 {
            return Err(HistoryStorageError(
                "source delivery journal order repair is still in progress".to_owned(),
            ));
        }
        let mut statement = connection
            .prepare(
                "SELECT id, stream, closed_at, identity, wire
                 FROM source_delivery_journal
                 ORDER BY (stream = 'tombstone') DESC, source_node_id, source_epoch,
                          stream, first_sequence, created_at, id",
            )
            .map_err(sqlite_error)?;
        statement
            .query_map([], source_delivery_journal_row)
            .map_err(sqlite_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sqlite_error)
    }

    pub(crate) fn source_delivery_journal_summary(&self) -> Result<SourceDeliveryJournalSummary> {
        self.source_delivery_journal_summary_with_caller("history_storage.source_delivery")
    }

    pub(crate) fn source_delivery_journal_summary_with_caller(
        &self,
        caller_class: &'static str,
    ) -> Result<SourceDeliveryJournalSummary> {
        let diagnostic = self.begin_diagnostic(
            HistoryStorageDiagnosticOperation::SourceDeliveryJournalSummary,
            caller_class,
        );
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            diagnostic.finish();
            return Ok(SourceDeliveryJournalSummary {
                pending_segments: 0,
                pending_bytes: 0,
                oldest: None,
                last_acknowledged_at: None,
                last_delivery_path: None,
                order_repairing: false,
                capacity_suspended: false,
            });
        };
        let state_diagnostic = self.begin_diagnostic(
            HistoryStorageDiagnosticOperation::SourceDeliveryJournalState,
            caller_class,
        );
        let state = connection
            .query_row(
                "SELECT pending_segments, pending_bytes, last_acknowledged_at,
                        last_delivery_path, order_repair_completed, capacity_suspended
                 FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                },
            )
            .map_err(sqlite_error)?;
        state_diagnostic.finish();
        let order_repairing = state.4 == 0;
        let oldest = if order_repairing || state.0 == 0 {
            None
        } else {
            let oldest_diagnostic = self.begin_diagnostic(
                HistoryStorageDiagnosticOperation::SourceDeliveryJournalOldest,
                caller_class,
            );
            let head = connection
                .query_row(
                    "SELECT id, stream, closed_at, source_node_id, source_epoch, first_sequence
                     FROM source_delivery_journal
                     ORDER BY (stream = 'tombstone') DESC, source_node_id, source_epoch,
                              stream, first_sequence, created_at, id
                     LIMIT 1",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(sqlite_error)?;
            let oldest = match head {
                None => None,
                Some((id, stream, closed_at, source_node_id, source_epoch, first_sequence)) => {
                    let cursor = if source_node_id.is_empty() {
                        // Rows written before the ordering columns were backfilled still need
                        // their signed wire to recover the cursor. This bounded fallback is
                        // only reached for such a legacy head, not for the steady state.
                        let wire = connection
                            .query_row(
                                "SELECT wire FROM source_delivery_journal WHERE id = ?1",
                                [&id],
                                |row| row.get::<_, Vec<u8>>(0),
                            )
                            .optional()
                            .map_err(sqlite_error)?;
                        wire.and_then(|wire| {
                            SignedSegment::from_wire(&wire).ok().map(|segment| {
                                let cursor = segment.canonical().first_cursor();
                                format!(
                                    "{}/{}/{}/{}",
                                    cursor.source_node_id(),
                                    cursor.source_epoch(),
                                    cursor.stream(),
                                    cursor.sequence()
                                )
                            })
                        })
                    } else {
                        Some(format!(
                            "{source_node_id}/{source_epoch}/{stream}/{first_sequence}"
                        ))
                    };
                    Some(SourceDeliveryJournalOldest {
                        id,
                        closed_at_unix_seconds: u64::try_from(closed_at).unwrap_or(u64::MAX),
                        cursor,
                    })
                }
            };
            oldest_diagnostic.finish();
            oldest
        };
        let summary = SourceDeliveryJournalSummary {
            pending_segments: usize::try_from(state.0).unwrap_or(usize::MAX),
            pending_bytes: u64::try_from(state.1).unwrap_or(u64::MAX),
            oldest,
            last_acknowledged_at: state.2.and_then(|value| u64::try_from(value).ok()),
            last_delivery_path: state.3,
            order_repairing,
            capacity_suspended: state.5 != 0,
        };
        diagnostic.finish();
        Ok(summary)
    }

    pub(crate) fn source_delivery_journal_capacity_suspended(&self) -> Result<bool> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(false);
        };
        connection
            .query_row(
                "SELECT capacity_suspended FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value != 0)
            .map_err(sqlite_error)
    }

    #[cfg(test)]
    pub(crate) fn source_delivery_journal_page(
        &self,
        limit: usize,
    ) -> Result<SourceDeliveryJournalPage> {
        self.source_delivery_journal_page_with_budget(
            limit,
            SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES,
            &[],
        )
    }

    pub(crate) fn source_delivery_journal_page_with_budget(
        &self,
        limit: usize,
        max_wire_bytes: usize,
        excluded_streams: &[String],
    ) -> Result<SourceDeliveryJournalPage> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(SourceDeliveryJournalPage::Ready(Vec::new()));
        };
        let order_repair_completed = connection
            .query_row(
                "SELECT order_repair_completed
                 FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(sqlite_error)?;
        if order_repair_completed == 0 {
            return Ok(SourceDeliveryJournalPage::Repairing);
        }
        let limit = limit.min(SOURCE_DELIVERY_JOURNAL_PAGE_MAX_SEGMENTS);
        if limit == 0 || max_wire_bytes == 0 {
            return Ok(SourceDeliveryJournalPage::Ready(Vec::new()));
        }
        let exclusion = source_journal_discard::excluded_stream_clause(excluded_streams, 2);
        let mut bindings = Vec::with_capacity(excluded_streams.len() + 1);
        bindings.push(rusqlite::types::Value::Integer(
            i64::try_from(limit).unwrap_or(i64::MAX),
        ));
        bindings.extend(
            excluded_streams
                .iter()
                .map(|stream| rusqlite::types::Value::Text(stream.clone())),
        );
        let mut statement = connection
            .prepare(&format!(
                "SELECT id, length(wire)
                 FROM source_delivery_journal
                 WHERE 1 = 1 {exclusion}
                 ORDER BY (stream = 'tombstone') DESC, source_node_id, source_epoch,
                          stream, first_sequence, created_at, id
                 LIMIT ?1"
            ))
            .map_err(sqlite_error)?;
        let mut ids = Vec::new();
        let mut wire_bytes = 0_usize;
        let mut rows = statement
            .query(rusqlite::params_from_iter(bindings.iter()))
            .map_err(sqlite_error)?;
        while let Some(row) = rows.next().map_err(sqlite_error)? {
            let id = row.get::<_, String>(0).map_err(sqlite_error)?;
            let row_bytes = usize::try_from(row.get::<_, i64>(1).map_err(sqlite_error)?)
                .map_err(|_| HistoryStorageError("negative journal wire length".to_owned()))?;
            if !ids.is_empty() && wire_bytes.saturating_add(row_bytes) > max_wire_bytes {
                break;
            }
            if ids.is_empty() && row_bytes > max_wire_bytes {
                break;
            }
            wire_bytes = wire_bytes.saturating_add(row_bytes);
            ids.push(id);
        }
        drop(rows);
        drop(statement);
        let mut page = Vec::with_capacity(ids.len());
        for id in ids {
            page.push(
                connection
                    .query_row(
                        "SELECT id, stream, closed_at, identity, wire
                         FROM source_delivery_journal WHERE id = ?1",
                        [id],
                        source_delivery_journal_row,
                    )
                    .map_err(sqlite_error)?,
            );
        }
        Ok(SourceDeliveryJournalPage::Ready(page))
    }

    pub(crate) fn repair_source_delivery_journal_order_page(
        &self,
    ) -> Result<SourceDeliveryJournalRepairProgress> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(SourceDeliveryJournalRepairProgress {
                processed: 0,
                completed: true,
            });
        };
        let transaction = connection.transaction().map_err(sqlite_error)?;
        let (cursor, order_repair_completed) = transaction
            .query_row(
                "SELECT order_repair_cursor_id, order_repair_completed
                 FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(sqlite_error)?;
        if order_repair_completed != 0 {
            transaction.commit().map_err(sqlite_error)?;
            return Ok(SourceDeliveryJournalRepairProgress {
                processed: 0,
                completed: true,
            });
        }
        let mut rows = Vec::new();
        let mut wire_bytes = 0_usize;
        let mut budget_exhausted = false;
        let mut read_row = |row: &rusqlite::Row<'_>| -> Result<bool> {
            let id = row.get::<_, String>(0).map_err(sqlite_error)?;
            let source_node_id = row.get::<_, String>(1).map_err(sqlite_error)?;
            let row_wire_bytes = usize::try_from(row.get::<_, i64>(2).map_err(sqlite_error)?)
                .map_err(|_| HistoryStorageError("negative journal wire length".to_owned()))?;
            if source_node_id.is_empty() {
                if rows.is_empty() && row_wire_bytes > SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES {
                    return Err(HistoryStorageError(
                        "source delivery journal repair row exceeds wire budget".to_owned(),
                    ));
                }
                if wire_bytes.saturating_add(row_wire_bytes)
                    > SOURCE_DELIVERY_JOURNAL_PAGE_MAX_WIRE_BYTES
                {
                    return Ok(false);
                }
                wire_bytes = wire_bytes.saturating_add(row_wire_bytes);
            }
            rows.push((id, source_node_id));
            Ok(true)
        };
        if let Some(cursor) = cursor.as_deref() {
            let mut statement = transaction
                .prepare(
                    "SELECT id, source_node_id, length(wire)
                     FROM source_delivery_journal
                     WHERE id > ?1
                     ORDER BY id
                     LIMIT ?2",
                )
                .map_err(sqlite_error)?;
            let mut query = statement
                .query(params![cursor, SOURCE_DELIVERY_JOURNAL_REPAIR_PAGE_SIZE])
                .map_err(sqlite_error)?;
            while let Some(row) = query.next().map_err(sqlite_error)? {
                if !read_row(row)? {
                    budget_exhausted = true;
                    break;
                }
            }
        } else {
            let mut statement = transaction
                .prepare(
                    "SELECT id, source_node_id, length(wire)
                     FROM source_delivery_journal
                     ORDER BY id
                     LIMIT ?1",
                )
                .map_err(sqlite_error)?;
            let mut query = statement
                .query([SOURCE_DELIVERY_JOURNAL_REPAIR_PAGE_SIZE])
                .map_err(sqlite_error)?;
            while let Some(row) = query.next().map_err(sqlite_error)? {
                if !read_row(row)? {
                    budget_exhausted = true;
                    break;
                }
            }
        }
        for (id, source_node_id) in &rows {
            if !source_node_id.is_empty() {
                continue;
            }
            let wire = transaction
                .query_row(
                    "SELECT wire FROM source_delivery_journal WHERE id = ?1",
                    [id],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .map_err(sqlite_error)?;
            let segment = SignedSegment::from_wire(&wire).map_err(|error| {
                HistoryStorageError(format!("invalid source delivery journal wire: {error}"))
            })?;
            let cursor = segment.canonical().first_cursor();
            transaction
                .execute(
                    "UPDATE source_delivery_journal
                     SET source_node_id = ?1, source_epoch = ?2, first_sequence = ?3
                     WHERE id = ?4",
                    params![
                        cursor.source_node_id(),
                        durable_i64(cursor.source_epoch(), "journal source epoch")?,
                        durable_i64(cursor.sequence(), "journal first sequence")?,
                        id,
                    ],
                )
                .map_err(sqlite_error)?;
            transaction
                .execute(
                    "UPDATE source_delivery_journal_state
                     SET epoch_high_water = MAX(epoch_high_water, ?1)
                     WHERE singleton = 1",
                    [durable_i64(cursor.source_epoch(), "journal source epoch")?],
                )
                .map_err(sqlite_error)?;
        }
        let completed =
            !budget_exhausted && rows.len() < SOURCE_DELIVERY_JOURNAL_REPAIR_PAGE_SIZE as usize;
        let next_cursor = rows.last().map(|(id, _)| id.as_str());
        transaction
            .execute(
                "UPDATE source_delivery_journal_state
                 SET order_repair_cursor_id = COALESCE(?1, order_repair_cursor_id),
                     order_repair_completed = ?2
                 WHERE singleton = 1",
                params![next_cursor, if completed { 1_i64 } else { 0_i64 }],
            )
            .map_err(sqlite_error)?;
        transaction.commit().map_err(sqlite_error)?;
        Ok(SourceDeliveryJournalRepairProgress {
            processed: rows.len(),
            completed,
        })
    }

    pub(crate) fn source_delivery_journal_max_epoch(&self) -> Result<Option<u64>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(None);
        };
        connection
            .query_row(
                "SELECT epoch_high_water
                 FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(sqlite_error)?
            .map(|value| {
                u64::try_from(value)
                    .map_err(|_| HistoryStorageError("negative journal epoch".to_owned()))
            })
            .transpose()
    }

    #[allow(dead_code)]
    pub(crate) fn acknowledge_source_delivery_journal(
        &self,
        ids: &[String],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
    ) -> Result<()> {
        self.acknowledge_source_delivery_journal_with_cursor(
            ids,
            acknowledged_at_unix_seconds,
            delivery_path,
            None,
        )
    }

    pub(crate) fn acknowledge_source_delivery_journal_with_cursor(
        &self,
        ids: &[String],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        replay_stream_cursor: Option<&str>,
    ) -> Result<()> {
        self.acknowledge_source_delivery_journal_inner(
            ids,
            acknowledged_at_unix_seconds,
            delivery_path,
            replay_stream_cursor,
            None,
            None,
        )
    }

    pub(crate) fn acknowledge_source_delivery_journal_with_cursor_and_control(
        &self,
        ids: &[String],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        replay_stream_cursor: Option<&str>,
        control_payload: &[u8],
    ) -> Result<()> {
        self.acknowledge_source_delivery_journal_inner(
            ids,
            acknowledged_at_unix_seconds,
            delivery_path,
            replay_stream_cursor,
            Some(control_payload),
            None,
        )
    }

    /// Acknowledge a delivered journal page and persist the control snapshot in the same
    /// transaction. Used where an in-memory terminal decision (a stream quarantine) must not be
    /// durable only through a later coalesced flush.
    pub(crate) fn acknowledge_source_delivery_journal_with_control_and_metrics(
        &self,
        ids: &[String],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        replay_stream_cursor: Option<&str>,
        control_payload: &[u8],
        attempt: Option<super::metrics::SourceDeliveryAttempt>,
    ) -> Result<()> {
        self.acknowledge_source_delivery_journal_inner(
            ids,
            acknowledged_at_unix_seconds,
            delivery_path,
            replay_stream_cursor,
            Some(control_payload),
            attempt,
        )
    }

    /// Acknowledge a delivered journal page without rewriting the control snapshot. The ACK
    /// removes durable rows and updates the journal state row; the runtime's in-memory replay
    /// window is reconstructed from the journal on restart, so a maintenance flush is enough.
    pub(crate) fn acknowledge_source_delivery_journal_with_cursor_and_optional_metrics(
        &self,
        ids: &[String],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        replay_stream_cursor: Option<&str>,
        attempt: Option<super::metrics::SourceDeliveryAttempt>,
    ) -> Result<()> {
        self.acknowledge_source_delivery_journal_inner(
            ids,
            acknowledged_at_unix_seconds,
            delivery_path,
            replay_stream_cursor,
            None,
            attempt,
        )
    }

    fn acknowledge_source_delivery_journal_inner(
        &self,
        ids: &[String],
        acknowledged_at_unix_seconds: Option<u64>,
        delivery_path: Option<&str>,
        replay_stream_cursor: Option<&str>,
        control_payload: Option<&[u8]>,
        source_attempt: Option<super::metrics::SourceDeliveryAttempt>,
    ) -> Result<()> {
        super::source_journal_ack::acknowledge_source_delivery_journal_inner(
            self,
            ids,
            acknowledged_at_unix_seconds,
            delivery_path,
            replay_stream_cursor,
            control_payload,
            source_attempt,
        )
    }
}

fn mark_capacity_suspended(connection: &Connection) -> Result<()> {
    connection
        .execute(
            "UPDATE source_delivery_journal_state
             SET capacity_suspended = 1
             WHERE singleton = 1",
            [],
        )
        .map_err(sqlite_error)?;
    Ok(())
}

fn source_delivery_journal_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<SourceDeliveryJournalRow> {
    let identity_bytes: Vec<u8> = row.get(3)?;
    let identity = serde_json::from_slice(&identity_bytes).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Blob, Box::new(error))
    })?;
    Ok(SourceDeliveryJournalRow {
        id: row.get(0)?,
        stream: row.get(1)?,
        closed_at_unix_seconds: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(u64::MAX),
        identity,
        wire: row.get(4)?,
    })
}
