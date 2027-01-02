use std::fs;
use std::time::{Duration, SystemTime};

use rusqlite::Connection;

use super::*;

fn write_legacy_db(path: &Path, rows: &[(&str, &[u8])]) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE history_snapshots (
                key TEXT PRIMARY KEY NOT NULL,
                payload BLOB NOT NULL
            );",
        )
        .unwrap();
    for (key, payload) in rows {
        connection
            .execute(
                "INSERT INTO history_snapshots (key, payload) VALUES (?1, ?2)",
                params![key, payload],
            )
            .unwrap();
    }
}

fn storage_meta(data_dir: &Path, key: &str) -> Option<i64> {
    let connection =
        Connection::open_with_flags(data_dir.join(SQLITE_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    read_meta_i64(&connection, key).unwrap()
}

#[test]
fn legacy_history_migration_skips_replica_and_migrates_mesh_telemetry() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_path = directory.path().join(LEGACY_SQLITE_FILE);
    write_legacy_db(
        &legacy_path,
        &[
            (STATE_KEY, b"legacy-state"),
            (REPOSITORY_REPLICA_KEY, b"replica"),
            (MESH_TELEMETRY_KEY, b"mesh"),
        ],
    );
    fs::write(directory.path().join("state.json"), b"old-json-state").unwrap();

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::Sqlite);
    assert_eq!(
        storage.read(STATE_KEY).unwrap(),
        Some(b"legacy-state".to_vec())
    );
    assert_eq!(storage.read(REPOSITORY_REPLICA_KEY).unwrap(), None);
    assert_eq!(
        storage.read(MESH_TELEMETRY_KEY).unwrap(),
        Some(b"mesh".to_vec())
    );
    assert_eq!(
        fs::read(directory.path().join("mesh").join("telemetry.json")).unwrap(),
        b"mesh"
    );
    assert!(legacy_path.exists());
    assert!(directory.path().join(SQLITE_FILE).is_file());
    assert_eq!(
        storage_meta(directory.path(), &migrated_meta_key(STATE_KEY)),
        Some(1)
    );
    assert!(storage_meta(directory.path(), MIGRATION_COMPLETED_KEY).is_some());
    assert_eq!(
        local_state_min_rollback_version(directory.path()).as_deref(),
        Some(crate::version::VERSION)
    );
}

#[test]
fn legacy_history_migration_is_idempotent_and_reopen_preserves_writes() {
    let directory = tempfile::tempdir().unwrap();
    write_legacy_db(
        &directory.path().join(LEGACY_SQLITE_FILE),
        &[(STATE_KEY, b"legacy-state")],
    );
    {
        let storage = LocalStateStorage::open(directory.path());
        storage.write(STATE_KEY, b"current-state").unwrap();
    }
    let reopened = LocalStateStorage::open(directory.path());
    assert_eq!(reopened.mode(), LocalStateMode::Sqlite);
    assert_eq!(
        reopened.read(STATE_KEY).unwrap(),
        Some(b"current-state".to_vec())
    );
}

#[test]
fn legacy_history_migration_preserves_node_history_deletion_guard() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_path = directory.path().join(LEGACY_SQLITE_FILE);
    write_legacy_db(&legacy_path, &[(STATE_KEY, b"legacy-state")]);
    let digest = [7u8; 32];
    {
        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE node_history_deletion_guard (
                    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                    version INTEGER NOT NULL,
                    digest BLOB NOT NULL
                );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO node_history_deletion_guard (singleton, version, digest)
                 VALUES (1, 3, ?1)",
                params![digest.as_slice()],
            )
            .unwrap();
    }

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::Sqlite);
    let connection = Connection::open(directory.path().join(SQLITE_FILE)).unwrap();
    let (version, stored): (i64, Vec<u8>) = connection
        .query_row(
            "SELECT version, digest FROM node_history_deletion_guard WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(version, 3);
    assert_eq!(stored, digest);
}

#[test]
fn legacy_history_migration_rejects_malformed_node_history_deletion_guard() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_path = directory.path().join(LEGACY_SQLITE_FILE);
    write_legacy_db(&legacy_path, &[(STATE_KEY, b"legacy-state")]);
    {
        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE node_history_deletion_guard (
                    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                    version INTEGER NOT NULL,
                    digest BLOB NOT NULL
                );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO node_history_deletion_guard (singleton, version, digest)
                 VALUES (1, 3, ?1)",
                params![vec![7u8; 16]],
            )
            .unwrap();
    }

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::Unavailable);
    assert!(!directory.path().join(SQLITE_FILE).exists());
    assert!(legacy_path.exists());
}

#[test]
fn legacy_history_migration_failure_is_fail_closed() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_path = directory.path().join(LEGACY_SQLITE_FILE);
    Connection::open(&legacy_path).unwrap();

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::Unavailable);
    assert!(storage.read(STATE_KEY).is_err());
    assert!(storage.write(STATE_KEY, b"state").is_err());
    assert!(!json_fallback_path(directory.path()).exists());
    assert!(!directory.path().join(SQLITE_FILE).exists());
    assert!(legacy_path.exists());
}

#[test]
fn json_fallback_marker_wins_over_existing_sqlite_and_downgrade_reads_it() {
    let directory = tempfile::tempdir().unwrap();
    {
        let storage = LocalStateStorage::open(directory.path());
        storage.write(STATE_KEY, b"sqlite-state").unwrap();
    }
    fs::write(directory.path().join("state.json"), b"json-state").unwrap();
    fs::write(json_fallback_path(directory.path()), b"json-fallback\n").unwrap();

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::DegradedJson);
    assert!(!storage.is_sqlite());
    assert_eq!(
        storage.read(STATE_KEY).unwrap(),
        Some(b"json-state".to_vec())
    );
    assert_eq!(
        read_desired_state_for_downgrade(directory.path()).unwrap(),
        Some(b"json-state".to_vec())
    );
}

#[test]
fn legacy_json_fallback_migrates_json_snapshots_and_removes_old_marker() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("state.json"), b"json-state").unwrap();
    fs::write(
        legacy_json_fallback_path(directory.path()),
        b"json-fallback\n",
    )
    .unwrap();

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::Sqlite);
    assert_eq!(
        storage.read(STATE_KEY).unwrap(),
        Some(b"json-state".to_vec())
    );
    assert!(!legacy_json_fallback_path(directory.path()).exists());
    assert!(directory.path().join("state.json").exists());
    assert_eq!(
        storage_meta(directory.path(), &migrated_meta_key(STATE_KEY)),
        Some(1)
    );
    assert_eq!(
        read_desired_state_for_downgrade(directory.path()).unwrap(),
        Some(b"json-state".to_vec())
    );
}

#[test]
fn completed_sqlite_ignores_leftover_legacy_fallback_marker() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("state.json"), b"json-state").unwrap();
    fs::write(
        legacy_json_fallback_path(directory.path()),
        b"json-fallback\n",
    )
    .unwrap();
    {
        let storage = LocalStateStorage::open(directory.path());
        assert_eq!(storage.mode(), LocalStateMode::Sqlite);
    }
    // Simulate a crash between the SQLite rename and legacy marker removal.
    fs::write(directory.path().join("state.json"), b"stale-json-state").unwrap();
    fs::write(
        legacy_json_fallback_path(directory.path()),
        b"json-fallback\n",
    )
    .unwrap();
    assert_eq!(
        read_desired_state_for_downgrade(directory.path()).unwrap(),
        Some(b"json-state".to_vec())
    );

    let reopened = LocalStateStorage::open(directory.path());
    assert_eq!(reopened.mode(), LocalStateMode::Sqlite);
    assert_eq!(
        reopened.read(STATE_KEY).unwrap(),
        Some(b"json-state".to_vec())
    );
    assert!(!legacy_json_fallback_path(directory.path()).exists());
    assert_eq!(
        read_desired_state_for_downgrade(directory.path()).unwrap(),
        Some(b"json-state".to_vec())
    );
}

#[test]
fn migration_backup_cleanup_removes_json_after_retention() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("state.json"), b"state").unwrap();
    fs::write(directory.path().join("usage.json"), b"usage").unwrap();
    {
        let storage = LocalStateStorage::open(directory.path());
        assert_eq!(storage.mode(), LocalStateMode::Sqlite);
    }
    let old = unix_seconds(SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60));
    {
        let connection = Connection::open(directory.path().join(SQLITE_FILE)).unwrap();
        write_meta_i64(&connection, MIGRATION_COMPLETED_KEY, old).unwrap();
    }
    let reopened = LocalStateStorage::open(directory.path());
    assert_eq!(reopened.mode(), LocalStateMode::Sqlite);
    assert!(!directory.path().join("state.json").exists());
    assert!(!directory.path().join("usage.json").exists());
    assert_eq!(reopened.read(STATE_KEY).unwrap(), Some(b"state".to_vec()));
    assert_eq!(reopened.read(USAGE_KEY).unwrap(), Some(b"usage".to_vec()));
}

#[test]
fn fresh_json_migration_failure_uses_persistent_fallback() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("state.json")).unwrap();

    let storage = LocalStateStorage::open(directory.path());
    assert_eq!(storage.mode(), LocalStateMode::DegradedJson);
    assert!(json_fallback_path(directory.path()).exists());
    assert!(!directory.path().join(SQLITE_FILE).exists());
}

#[test]
fn migration_lock_is_exclusive_and_released() {
    let directory = tempfile::tempdir().unwrap();
    let held = MigrationLock::try_acquire(directory.path())
        .unwrap()
        .expect("first migration lock");
    assert!(
        MigrationLock::try_acquire(directory.path())
            .unwrap()
            .is_none(),
        "a second migration lock must fail while the first is held"
    );
    drop(held);
    assert!(
        MigrationLock::try_acquire(directory.path())
            .unwrap()
            .is_some(),
        "migration lock must be released when dropped"
    );
}

#[test]
fn sqlite_write_failure_switches_to_json_and_survives_restart() {
    let directory = tempfile::tempdir().unwrap();
    let storage = LocalStateStorage::open(directory.path());
    storage.write(STATE_KEY, b"sqlite-state").unwrap();
    {
        let mut backend = storage.lock_backend();
        let Backend::Sqlite(connection) = &mut *backend else {
            panic!("expected SQLite backend");
        };
        connection.execute_batch("PRAGMA query_only = ON;").unwrap();
    }
    storage.write(STATE_KEY, b"json-state").unwrap();
    assert_eq!(storage.mode(), LocalStateMode::DegradedJson);
    assert_eq!(
        storage.read(STATE_KEY).unwrap(),
        Some(b"json-state".to_vec())
    );
    assert!(json_fallback_path(directory.path()).exists());
    drop(storage);

    let reopened = LocalStateStorage::open(directory.path());
    assert_eq!(reopened.mode(), LocalStateMode::DegradedJson);
    assert_eq!(
        reopened.read(STATE_KEY).unwrap(),
        Some(b"json-state".to_vec())
    );
}

#[test]
fn handles_for_one_directory_share_the_same_backend() {
    let directory = tempfile::tempdir().unwrap();
    let first = LocalStateStorage::open(directory.path());
    let second = LocalStateStorage::open(directory.path());
    first.write(STATE_KEY, b"sqlite-state").unwrap();
    {
        let mut backend = first.lock_backend();
        let Backend::Sqlite(connection) = &mut *backend else {
            panic!("expected SQLite backend");
        };
        connection.execute_batch("PRAGMA query_only = ON;").unwrap();
    }
    first.write(STATE_KEY, b"json-state").unwrap();
    assert_eq!(first.mode(), LocalStateMode::DegradedJson);
    assert_eq!(second.mode(), LocalStateMode::DegradedJson);
    assert_eq!(
        second.read(STATE_KEY).unwrap(),
        Some(b"json-state".to_vec())
    );
}

#[test]
fn marker_write_failure_keeps_sqlite_and_returns_error() {
    let directory = tempfile::tempdir().unwrap();
    let storage = LocalStateStorage::open(directory.path());
    storage.write(STATE_KEY, b"sqlite-state").unwrap();
    let marker = json_fallback_path(directory.path());
    fs::create_dir(&marker).unwrap();
    {
        let mut backend = storage.lock_backend();
        let Backend::Sqlite(connection) = &mut *backend else {
            panic!("expected SQLite backend");
        };
        connection.execute_batch("PRAGMA query_only = ON;").unwrap();
    }
    assert!(storage.write(STATE_KEY, b"json-state").is_err());
    assert_eq!(storage.mode(), LocalStateMode::Sqlite);
    assert!(marker.is_dir());
}
