use std::fs;
use std::os::fd::AsRawFd;
use std::sync::mpsc;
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
fn migration_lock_waits_for_active_migration() {
    let directory = tempfile::tempdir().unwrap();
    let lock_path = directory.path().join("local_state.sqlite3.migration.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let (sender, receiver) = mpsc::channel();
    let path = directory.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        let storage = LocalStateStorage::open(&path);
        sender.send(storage.mode()).unwrap();
    });
    assert!(receiver.recv_timeout(Duration::from_millis(150)).is_err());
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
        LocalStateMode::Sqlite
    );
    handle.join().unwrap();
}
