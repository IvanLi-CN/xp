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

#[tokio::test]
async fn legacy_buffer_schema_drops_enqueued_columns_and_pending_indexes() {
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
                payload BLOB NOT NULL
            );
            CREATE INDEX uptime_observations_pending
                ON uptime_observations (enqueued, observed_at_unix_seconds, id);
            CREATE TABLE uptime_capture_gaps (
                id TEXT PRIMARY KEY,
                monitor_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                observer_node_id TEXT NOT NULL,
                interval_seconds INTEGER NOT NULL,
                observer_set_node_ids_json BLOB NOT NULL,
                start_slot_unix_seconds INTEGER NOT NULL,
                end_slot_unix_seconds INTEGER NOT NULL,
                enqueued INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX uptime_capture_gaps_pending
                ON uptime_capture_gaps (enqueued, end_slot_unix_seconds, id);
            CREATE INDEX uptime_capture_gaps_coalesce
                ON uptime_capture_gaps
                (monitor_id, revision, observer_node_id, interval_seconds, enqueued,
                 end_slot_unix_seconds);
            INSERT INTO uptime_observations VALUES (
                'obs-1', 'monitor', 1, 'node', 60, 60, 0, 0, x'7b7d'
            );
            INSERT INTO uptime_capture_gaps VALUES (
                'gap-1', 'monitor', 1, 'node', 60, x'5b5d', 60, 120, 0
            );
            ",
        )
        .unwrap();
    drop(connection);

    let handle = UptimeHandle::load(temporary.path()).unwrap();
    let connection = Connection::open(&path).unwrap();
    let observations_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'uptime_observations'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let gaps_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'uptime_capture_gaps'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let coalesce_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'index' AND name = 'uptime_capture_gaps_coalesce'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!observations_sql.contains("enqueued"));
    assert!(!gaps_sql.contains("enqueued"));
    assert!(!coalesce_sql.contains("enqueued"));
    for index in ["uptime_observations_pending", "uptime_capture_gaps_pending"] {
        let exists: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(exists, None, "legacy index {index} must be removed");
    }
    let observations: i64 = connection
        .query_row("SELECT COUNT(*) FROM uptime_observations", [], |row| {
            row.get(0)
        })
        .unwrap();
    let gaps: i64 = connection
        .query_row("SELECT COUNT(*) FROM uptime_capture_gaps", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(observations, 1);
    assert_eq!(gaps, 1);
    assert_eq!(handle.buffer_status().await.unwrap().entries, 1);
}
