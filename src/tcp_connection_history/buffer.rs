use std::path::Path;

use rusqlite::{Connection, params};

use crate::{
    history_buffer::{self, BufferDropStats, TCP_MAX_BYTES, TCP_MAX_ENTRIES},
    sqlite_maintenance::{DRAIN_VACUUM_PAGES, maintain_local_sqlite},
};

pub(super) fn tcp_buffer_bytes(connection: &Connection) -> Result<u64, rusqlite::Error> {
    let pages: i64 = connection.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let freelist: i64 = connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let page_size: i64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let live_pages = pages.saturating_sub(freelist).max(0) as u64;
    Ok(live_pages.saturating_mul(page_size.max(0) as u64))
}

pub(super) fn enforce_buffer_cap(
    connection: &mut Connection,
    data_dir: &Path,
    entries: &mut u64,
    stats: &mut BufferDropStats,
) -> Result<(), rusqlite::Error> {
    enforce_buffer_cap_with_limits(
        connection,
        data_dir,
        TCP_MAX_ENTRIES,
        TCP_MAX_BYTES,
        entries,
        stats,
    )
}

pub(super) fn enforce_buffer_cap_with_limits(
    connection: &mut Connection,
    data_dir: &Path,
    max_entries: u64,
    max_bytes: u64,
    entries: &mut u64,
    stats: &mut BufferDropStats,
) -> Result<(), rusqlite::Error> {
    let mut dropped_entries = 0_u64;
    let mut dropped_bytes = 0_u64;
    let mut iterations = 0_u64;
    loop {
        iterations = iterations.saturating_add(1);
        if iterations > 100_000 {
            break;
        }
        let bytes = tcp_buffer_bytes(connection)?;
        if *entries <= max_entries && bytes <= max_bytes {
            break;
        }
        let entry_excess = (*entries).saturating_sub(max_entries);
        let batch = if bytes <= max_bytes && entry_excess > 0 {
            entry_excess.min(64) as i64
        } else {
            64
        };
        let raw_min: Option<i64> =
            connection.query_row("SELECT MIN(minute_unix) FROM minute_header", [], |row| {
                row.get(0)
            })?;
        let rollup_min: Option<i64> =
            connection.query_row("SELECT MIN(bucket_unix) FROM rollup_bucket", [], |row| {
                row.get(0)
            })?;
        let delete_raw = match (raw_min, rollup_min) {
            (Some(raw), Some(rollup)) => raw <= rollup,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if !delete_raw {
            let dropped_rollups = connection.execute(
                "DELETE FROM rollup_bucket WHERE rowid IN (
                    SELECT rowid FROM rollup_bucket
                    ORDER BY bucket_unix ASC, node_id ASC LIMIT ?1
                 )",
                params![batch],
            )?;
            if dropped_rollups == 0 {
                break;
            }
            dropped_entries = dropped_entries.saturating_add(dropped_rollups as u64);
            *entries = entries.saturating_sub(dropped_rollups as u64);
            let _ = maintain_local_sqlite(connection, data_dir, DRAIN_VACUUM_PAGES, true);
            let after_vacuum = tcp_buffer_bytes(connection)?;
            dropped_bytes = dropped_bytes.saturating_add(bytes.saturating_sub(after_vacuum));
            continue;
        }
        let victims = {
            let mut statement = connection.prepare(
                "SELECT node_id, minute_unix FROM minute_header
                 ORDER BY minute_unix ASC, node_id ASC LIMIT ?1",
            )?;
            statement
                .query_map([batch], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        if victims.is_empty() {
            break;
        }
        let transaction = connection.transaction()?;
        let mut batch_removed = 0_u64;
        for (node_id, minute_unix) in &victims {
            let subjects = transaction.execute(
                "DELETE FROM minute_subject WHERE node_id = ?1 AND minute_unix = ?2",
                params![node_id, minute_unix],
            )?;
            let headers = transaction.execute(
                "DELETE FROM minute_header WHERE node_id = ?1 AND minute_unix = ?2",
                params![node_id, minute_unix],
            )?;
            batch_removed = batch_removed
                .saturating_add(subjects as u64)
                .saturating_add(headers as u64);
        }
        transaction.commit()?;
        *entries = entries.saturating_sub(batch_removed);
        dropped_entries = dropped_entries.saturating_add(batch_removed);
        let _ = maintain_local_sqlite(connection, data_dir, DRAIN_VACUUM_PAGES, true);
        let after_vacuum = tcp_buffer_bytes(connection)?;
        let reclaimed = bytes.saturating_sub(after_vacuum);
        dropped_bytes = dropped_bytes.saturating_add(reclaimed);
        if reclaimed == 0 && *entries <= max_entries && bytes > max_bytes {
            break;
        }
    }
    if dropped_entries > 0 || dropped_bytes > 0 {
        let now = history_buffer::current_unix_seconds();
        history_buffer::record_drop(connection, dropped_entries, dropped_bytes, now)?;
        history_buffer::apply_drop_stats(stats, dropped_entries, dropped_bytes, now);
    }
    Ok(())
}
