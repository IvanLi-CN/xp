use super::{Result, SQLITE_FILE, sqlite_error};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::path::Path;
use std::time::Duration;

const MIN_ROLLBACK_VERSION_KEY: &str = "min_rollback_version";

pub(crate) fn local_state_min_rollback_version(data_dir: &Path) -> Option<String> {
    let path = data_dir.join(SQLITE_FILE);
    if !path.is_file() {
        return None;
    }
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = connection.busy_timeout(Duration::from_secs(2));
    read_meta_text(&connection, MIN_ROLLBACK_VERSION_KEY)
        .ok()
        .flatten()
}

pub(super) fn write_min_rollback_version(connection: &Connection) -> Result<()> {
    write_meta_text(
        connection,
        MIN_ROLLBACK_VERSION_KEY,
        crate::version::VERSION,
    )
}

pub(super) fn read_meta_i64(connection: &Connection, key: &str) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT value FROM local_storage_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)
}

pub(super) fn write_meta_i64(connection: &Connection, key: &str, value: i64) -> Result<()> {
    connection
        .execute(
            "INSERT INTO local_storage_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map(|_| ())
        .map_err(sqlite_error)
}

fn read_meta_text(connection: &Connection, key: &str) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM local_storage_meta_text WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)
}

fn write_meta_text(connection: &Connection, key: &str, value: &str) -> Result<()> {
    connection
        .execute(
            "INSERT INTO local_storage_meta_text (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map(|_| ())
        .map_err(sqlite_error)
}
