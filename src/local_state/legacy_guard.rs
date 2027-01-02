use rusqlite::{Connection, OptionalExtension};

use super::{LocalStateError, Result, sqlite_error};

pub(super) fn read_legacy_node_history_guard(
    connection: &Connection,
) -> Result<Option<(i64, Vec<u8>)>> {
    let has_table = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'node_history_deletion_guard')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sqlite_error)?;
    if !has_table {
        return Ok(None);
    }
    let guard = connection
        .query_row(
            "SELECT version, digest FROM node_history_deletion_guard WHERE singleton = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()
        .map_err(sqlite_error)?;
    match guard {
        Some((version, digest)) if version >= 0 && digest.len() == 32 => {
            Ok(Some((version, digest)))
        }
        _ => Err(LocalStateError(
            "legacy node history deletion guard is invalid".into(),
        )),
    }
}
