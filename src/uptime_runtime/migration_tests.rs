use rusqlite::{Connection, OptionalExtension};
use tempfile::TempDir;

use super::UptimeHandle;

#[test]
fn legacy_rebuild_recreates_the_local_slot_index() {
    let temporary = TempDir::new().unwrap();
    let path = temporary.path().join("uptime.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "
            CREATE TABLE uptime_observations (
                id TEXT PRIMARY KEY,
                monitor_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                observer_node_id TEXT NOT NULL,
                slot_unix_seconds INTEGER NOT NULL,
                observed_at_unix_seconds INTEGER NOT NULL,
                ad_hoc INTEGER NOT NULL,
                enqueued INTEGER NOT NULL DEFAULT 0,
                payload BLOB NOT NULL,
                UNIQUE (monitor_id, revision, observer_node_id, slot_unix_seconds, ad_hoc)
            );
            ",
        )
        .unwrap();
    drop(connection);

    let _handle = UptimeHandle::load(temporary.path()).unwrap();
    let connection = Connection::open(&path).unwrap();
    let local_slot_index: Option<String> = connection
        .query_row(
            "SELECT name FROM sqlite_master
             WHERE type = 'index' AND name = 'uptime_observations_local_slot'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(
        local_slot_index.as_deref(),
        Some("uptime_observations_local_slot"),
        "legacy rebuild must recreate the local slot index"
    );
}
