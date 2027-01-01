//! Local node state and snapshot persistence.
//!
//! History Repository storage is gone; this module only keeps the local JSON snapshots that
//! ordinary nodes need across restarts. It migrates snapshots out of the legacy
//! `history.sqlite3` file once, then never writes that file again.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tracing::warn;

pub(crate) const STATE_KEY: &str = "persistent_state";
pub(crate) const USAGE_KEY: &str = "traffic_usage";
pub(crate) const INBOUND_IP_USAGE_KEY: &str = "inbound_ip_usage";
pub(crate) const TCP_CONNECTION_USAGE_KEY: &str = "tcp_connection_usage";
pub(crate) const NODE_HISTORY_KEY: &str = "node_history";
pub(crate) const MESH_TELEMETRY_KEY: &str = "mesh_telemetry";
pub(crate) const REPOSITORY_REPLICA_KEY: &str = "repository_replica";

const SQLITE_FILE: &str = "local_state.sqlite3";
const LEGACY_SQLITE_FILE: &str = "history.sqlite3";
const SQLITE_STAGING_FILE: &str = "local_state.sqlite3.migrating";
const JSON_FALLBACK_FILE: &str = "local_state.sqlite3.json-fallback";
const LEGACY_JSON_FALLBACK_FILE: &str = "history.sqlite3.json-fallback";
const BACKUP_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MIGRATION_COMPLETED_KEY: &str = "migration_completed_at";

const SOURCES: [LocalSource; 5] = [
    LocalSource::new(STATE_KEY, "state.json"),
    LocalSource::new(USAGE_KEY, "usage.json"),
    LocalSource::new(INBOUND_IP_USAGE_KEY, "inbound_ip_usage.json"),
    LocalSource::new(TCP_CONNECTION_USAGE_KEY, "tcp_connection_usage.json"),
    LocalSource::new(NODE_HISTORY_KEY, "node_history_cache.json"),
];

#[derive(Clone, Copy)]
struct LocalSource {
    key: &'static str,
    relative_path: &'static str,
}

impl LocalSource {
    const fn new(key: &'static str, relative_path: &'static str) -> Self {
        Self { key, relative_path }
    }

    fn path(self, data_dir: &Path) -> PathBuf {
        data_dir.join(self.relative_path)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LocalStateError(String);

impl std::fmt::Display for LocalStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for LocalStateError {}

type Result<T, E = LocalStateError> = std::result::Result<T, E>;

#[derive(Clone)]
pub(crate) struct LocalStateStorage {
    data_dir: Arc<PathBuf>,
    backend: Arc<Mutex<Backend>>,
}

impl std::fmt::Debug for LocalStateStorage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalStateStorage")
            .field("data_dir", &self.data_dir)
            .field("sqlite", &self.is_sqlite())
            .finish()
    }
}

pub(crate) enum Backend {
    Sqlite(Connection),
    Json,
    Unavailable(LocalStateError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalStateMode {
    Sqlite,
    DegradedJson,
    Unavailable,
}

impl LocalStateStorage {
    pub(crate) fn open(data_dir: &Path) -> Self {
        let data_dir = Arc::new(normalize_data_dir(data_dir));
        let backend = shared_backend(&data_dir);
        let storage = Self { data_dir, backend };
        storage.cleanup_expired_backups_at(SystemTime::now());
        storage
    }

    fn cleanup_expired_backups_at(&self, now: SystemTime) {
        let mut backend = self.lock_backend();
        let Backend::Sqlite(connection) = &mut *backend else {
            return;
        };
        let Ok(Some(completed_at)) = read_meta_i64(connection, MIGRATION_COMPLETED_KEY) else {
            return;
        };
        let completed_at =
            UNIX_EPOCH + Duration::from_secs(u64::try_from(completed_at).unwrap_or(0));
        if now.duration_since(completed_at).unwrap_or_default() < BACKUP_RETENTION {
            return;
        }
        for source in SOURCES {
            if read_meta_i64(connection, &migrated_meta_key(source.key))
                .ok()
                .flatten()
                .is_none()
            {
                continue;
            }
            let path = source.path(&self.data_dir);
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                warn!(
                    error = %error,
                    path = %path.display(),
                    "remove expired JSON state backup"
                );
            }
        }
    }

    pub(crate) fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let mut backend = self.lock_backend();
        match &mut *backend {
            Backend::Sqlite(connection) => match read_sqlite(connection, key) {
                Ok(value) => Ok(value),
                Err(error) => {
                    warn!(
                        error = %error,
                        key,
                        local_state_mode = "degraded_json",
                        "local state storage degraded; returning to JSON snapshots"
                    );
                    switch_to_json(&mut backend, &self.data_dir);
                    if matches!(*backend, Backend::Json) {
                        read_json(source_path(&self.data_dir, key))
                    } else {
                        Err(error)
                    }
                }
            },
            Backend::Json => read_json(source_path(&self.data_dir, key)),
            Backend::Unavailable(error) => Err(error.clone()),
        }
    }

    pub(crate) fn write(&self, key: &str, payload: &[u8]) -> Result<()> {
        let mut backend = self.lock_backend();
        match &mut *backend {
            Backend::Sqlite(connection) => {
                match write_sqlite(connection, &self.data_dir, key, payload) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        warn!(
                            error = %error,
                            key,
                            local_state_mode = "degraded_json",
                            "local state storage degraded; returning to JSON snapshots"
                        );
                        switch_to_json(&mut backend, &self.data_dir);
                        if matches!(*backend, Backend::Json) {
                            write_json(source_path(&self.data_dir, key), payload)
                        } else {
                            Err(error)
                        }
                    }
                }
            }
            Backend::Json => write_json(source_path(&self.data_dir, key), payload),
            Backend::Unavailable(error) => Err(error.clone()),
        }
    }

    pub(crate) fn is_sqlite(&self) -> bool {
        matches!(&*self.lock_backend(), Backend::Sqlite(_))
    }

    pub(crate) fn mode(&self) -> LocalStateMode {
        match &*self.lock_backend() {
            Backend::Sqlite(_) => LocalStateMode::Sqlite,
            Backend::Json => LocalStateMode::DegradedJson,
            Backend::Unavailable(_) => LocalStateMode::Unavailable,
        }
    }

    pub(crate) fn lock_backend(&self) -> std::sync::MutexGuard<'_, Backend> {
        self.backend
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Prove a specific removal in the saved membership operation and saved node set.
    pub(crate) fn saved_state_confirms_node_removal(
        &self,
        node_id: &str,
        operation_id: &str,
    ) -> Result<bool> {
        let mut backend = self.lock_backend();
        let connection = sqlite_connection(&mut backend)?
            .ok_or_else(|| LocalStateError("durable node membership requires SQLite".into()))?;
        let state: Option<(Option<String>, bool, bool)> = connection
            .query_row(
                "SELECT json_type(CAST(payload AS TEXT), '$.nodes'),
                    EXISTS(SELECT 1 FROM json_each(
                           CAST(local_snapshots.payload AS TEXT), '$.nodes')
                           WHERE key = ?2),
                    EXISTS(SELECT 1 FROM json_each(
                           CAST(local_snapshots.payload AS TEXT), '$.membership_operations')
                           WHERE key = ?3 AND json_extract(value, '$.operation_id') = ?3
                             AND json_extract(value, '$.node_id') = ?2
                             AND json_extract(value, '$.kind') = 'remove_node'
                             AND json_extract(value, '$.phase')
                                 IN ('membership_removed', 'completed'))
                 FROM local_snapshots WHERE key = ?1",
                params![STATE_KEY, node_id, operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(sqlite_error)?;
        match state {
            Some((Some(kind), present, removal)) if kind == "object" => Ok(!present && removal),
            _ => Err(LocalStateError(
                "durable cluster membership is unavailable".into(),
            )),
        }
    }

    /// Check the saved cluster snapshot, rather than a possibly uncommitted in-memory mutation.
    pub(crate) fn saved_state_lacks_node(&self, node_id: &str) -> Result<bool> {
        let mut backend = self.lock_backend();
        let connection = sqlite_connection(&mut backend)?
            .ok_or_else(|| LocalStateError("durable node membership requires SQLite".into()))?;
        let state: Option<(Option<String>, bool)> = connection
            .query_row(
                "SELECT json_type(CAST(payload AS TEXT), '$.nodes'), EXISTS(
                    SELECT 1 FROM json_each(CAST(local_snapshots.payload AS TEXT), '$.nodes')
                    WHERE key = ?2
                 ) FROM local_snapshots WHERE key = ?1",
                params![STATE_KEY, node_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sqlite_error)?;
        match state {
            Some((Some(kind), present)) if kind == "object" => Ok(!present),
            _ => Err(LocalStateError(
                "durable cluster membership is unavailable".into(),
            )),
        }
    }

    /// Commit deletion version and node history in one SQLite transaction without JSON fallback.
    pub(crate) fn write_node_history_guarded(
        &self,
        payload: &[u8],
        version: u64,
        digest: &[u8; 32],
    ) -> Result<()> {
        let mut backend = self.lock_backend();
        let connection = sqlite_connection(&mut backend)?
            .ok_or_else(|| LocalStateError("guarded node history requires SQLite".into()))?;
        let transaction = connection.transaction().map_err(sqlite_error)?;
        ensure_node_history_guard_schema(&transaction)?;
        let version = version_number(version)?;
        if let Some((previous, previous_digest)) = current_guard(&transaction)? {
            if version < previous || (version == previous && previous_digest != digest.as_slice()) {
                return Err(LocalStateError(
                    "node deletion version conflicts with durable state".into(),
                ));
            }
            if snapshot_version(&transaction)?.unwrap_or(0) != previous {
                return Err(LocalStateError(
                    "node deletion snapshot version diverged".into(),
                ));
            }
        } else if snapshot_version(&transaction)?.unwrap_or(0) > version {
            return Err(LocalStateError(
                "node deletion version would roll back".into(),
            ));
        }
        transaction
            .execute(
                "INSERT INTO node_history_deletion_guard(singleton,version,digest) VALUES(1,?1,?2)
             ON CONFLICT(singleton) DO UPDATE SET version=excluded.version,digest=excluded.digest",
                params![version, digest.as_slice()],
            )
            .map_err(sqlite_error)?;
        write_snapshot(&transaction, NODE_HISTORY_KEY, payload)?;
        transaction.commit().map_err(sqlite_error)?;
        let _ = crate::sqlite_maintenance::maintain_local_sqlite(
            connection,
            &self.data_dir,
            crate::sqlite_maintenance::INCREMENTAL_VACUUM_PAGES,
            false,
        );
        Ok(())
    }

    /// Initialize legacy metadata once, then prove the in-memory state matches SQLite.
    pub(crate) fn check_node_history_guard(&self, version: u64, digest: &[u8; 32]) -> Result<()> {
        let mut backend = self.lock_backend();
        let connection = sqlite_connection(&mut backend)?
            .ok_or_else(|| LocalStateError("guarded node history requires SQLite".into()))?;
        let transaction = connection.transaction().map_err(sqlite_error)?;
        ensure_node_history_guard_schema(&transaction)?;
        let version = version_number(version)?;
        if snapshot_version(&transaction)?.unwrap_or(0) != version {
            return Err(LocalStateError(
                "node deletion snapshot version diverged".into(),
            ));
        }
        match current_guard(&transaction)? {
            Some((stored, hash)) if stored == version && hash == digest.as_slice() => {}
            Some(_) => return Err(LocalStateError("node deletion guard changed".into())),
            None => {
                transaction
                    .execute(
                        "INSERT INTO node_history_deletion_guard(singleton,version,digest) \
                     VALUES(1,?1,?2)",
                        params![version, digest.as_slice()],
                    )
                    .map_err(sqlite_error)?;
            }
        }
        transaction.commit().map_err(sqlite_error)?;
        Ok(())
    }
}

fn ensure_node_history_guard_schema(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS node_history_deletion_guard (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            version INTEGER NOT NULL, digest BLOB NOT NULL);",
        )
        .map_err(sqlite_error)
}

fn version_number(version: u64) -> Result<i64> {
    i64::try_from(version).map_err(|_| LocalStateError("node deletion version exhausted".into()))
}

fn snapshot_version(connection: &Connection) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT COALESCE(json_extract(CAST(payload AS TEXT), '$.deletion_version'), 0)
         FROM local_snapshots WHERE key = ?1",
            [NODE_HISTORY_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)
}

fn current_guard(connection: &Connection) -> Result<Option<(i64, Vec<u8>)>> {
    connection
        .query_row(
            "SELECT version, digest FROM node_history_deletion_guard
         WHERE singleton = 1 AND length(digest) = 32",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sqlite_error)
}

pub(crate) fn read_legacy_mesh_telemetry(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    let legacy_path = data_dir.join(LEGACY_SQLITE_FILE);
    if legacy_path.is_file()
        && let Ok(connection) =
            Connection::open_with_flags(&legacy_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        && let Ok(Some(payload)) = read_legacy_sqlite(&connection, MESH_TELEMETRY_KEY)
    {
        return Ok(Some(payload));
    }
    let current_path = data_dir.join(SQLITE_FILE);
    match fs::metadata(&current_path) {
        Ok(meta) if meta.is_file() => {
            let connection =
                Connection::open_with_flags(&current_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(sqlite_error)?;
            read_sqlite(&connection, MESH_TELEMETRY_KEY)
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

pub(crate) fn read_desired_state_for_downgrade(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    if json_fallback_path(data_dir).exists() || legacy_json_fallback_path(data_dir).exists() {
        return read_json(source_path(data_dir, STATE_KEY));
    }
    for file in [SQLITE_FILE, LEGACY_SQLITE_FILE] {
        let path = data_dir.join(file);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let connection =
                    Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .map_err(sqlite_error)?;
                connection
                    .busy_timeout(std::time::Duration::from_secs(2))
                    .map_err(sqlite_error)?;
                let payload = if file == LEGACY_SQLITE_FILE {
                    read_legacy_sqlite(&connection, STATE_KEY)?
                } else {
                    read_sqlite(&connection, STATE_KEY)?
                };
                if payload.is_some() {
                    return Ok(payload);
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    read_json(source_path(data_dir, STATE_KEY))
}

pub(crate) fn local_state_migration_completed(data_dir: &Path) -> bool {
    let path = data_dir.join(SQLITE_FILE);
    if !path.is_file() {
        return false;
    }
    let Ok(connection) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let _ = connection.busy_timeout(Duration::from_secs(2));
    read_meta_i64(&connection, MIGRATION_COMPLETED_KEY)
        .ok()
        .flatten()
        .is_some()
}

fn shared_backend(data_dir: &Path) -> Arc<Mutex<Backend>> {
    let registry = backend_registry();
    let mut registry = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    registry.retain(|_, backend| backend.strong_count() > 0);
    if let Some(backend) = registry.get(data_dir).and_then(Weak::upgrade) {
        return backend;
    }

    let backend = open_backend(data_dir);
    let backend = Arc::new(Mutex::new(backend));
    registry.insert(data_dir.to_path_buf(), Arc::downgrade(&backend));
    backend
}

static BACKEND_REGISTRY: LazyLock<Mutex<BTreeMap<PathBuf, Weak<Mutex<Backend>>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn backend_registry() -> &'static Mutex<BTreeMap<PathBuf, Weak<Mutex<Backend>>>> {
    &BACKEND_REGISTRY
}

fn normalize_data_dir(data_dir: &Path) -> PathBuf {
    fs::canonicalize(data_dir).unwrap_or_else(|_| {
        if data_dir.is_absolute() {
            data_dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|current_dir| current_dir.join(data_dir))
                .unwrap_or_else(|_| data_dir.to_path_buf())
        }
    })
}

fn json_fallback_path(data_dir: &Path) -> PathBuf {
    data_dir.join(JSON_FALLBACK_FILE)
}

fn legacy_json_fallback_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LEGACY_JSON_FALLBACK_FILE)
}

fn migrated_meta_key(key: &str) -> String {
    format!("migrated:{key}")
}

fn open_backend(data_dir: &Path) -> Backend {
    let db_path = data_dir.join(SQLITE_FILE);
    match fs::metadata(&db_path) {
        Ok(metadata) if metadata.is_file() => {
            if json_fallback_path(data_dir).exists() || legacy_json_fallback_path(data_dir).exists()
            {
                return Backend::Json;
            }
            match open_sqlite(data_dir) {
                Ok(connection) => Backend::Sqlite(connection),
                Err(error) => {
                    warn!(
                        error = %error,
                        path = %db_path.display(),
                        local_state_mode = "unavailable",
                        "existing local state SQLite failed startup preparation"
                    );
                    Backend::Unavailable(error)
                }
            }
        }
        Ok(_) => Backend::Unavailable(LocalStateError(
            "local state SQLite path is not a file".into(),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if json_fallback_path(data_dir).exists() {
                Backend::Json
            } else {
                match open_sqlite(data_dir) {
                    Ok(connection) => Backend::Sqlite(connection),
                    Err(error) => {
                        if legacy_json_fallback_path(data_dir).exists() {
                            return Backend::Json;
                        }
                        if data_dir.join(LEGACY_SQLITE_FILE).is_file() {
                            warn!(
                                error = %error,
                                path = %db_path.display(),
                                local_state_mode = "unavailable",
                                "history SQLite migration failed; refusing JSON fallback"
                            );
                            return Backend::Unavailable(error);
                        }
                        warn!(
                            error = %error,
                            path = %db_path.display(),
                            local_state_mode = "degraded_json",
                            "local state storage degraded; continuing with JSON snapshots"
                        );
                        let _ = mark_json_fallback(data_dir);
                        Backend::Json
                    }
                }
            }
        }
        Err(error) => Backend::Unavailable(LocalStateError(format!(
            "cannot inspect local state SQLite: {}",
            io_error(error)
        ))),
    }
}

fn open_sqlite(data_dir: &Path) -> Result<Connection> {
    fs::create_dir_all(data_dir).map_err(io_error)?;
    let db_path = data_dir.join(SQLITE_FILE);
    match fs::metadata(&db_path) {
        Ok(metadata) if metadata.is_file() => {
            let mut connection = Connection::open(&db_path).map_err(sqlite_error)?;
            crate::sqlite_maintenance::configure_local_sqlite(&connection).map_err(sqlite_error)?;
            ensure_schema(&mut connection)?;
            Ok(connection)
        }
        Ok(_) => Err(LocalStateError(
            "local state SQLite path is not a file".into(),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let _lock = MigrationLock::acquire(data_dir)?;
            if db_path.is_file() {
                return open_sqlite(data_dir);
            }
            let legacy_json_fallback = legacy_json_fallback_path(data_dir).exists();
            let legacy = data_dir.join(LEGACY_SQLITE_FILE);
            if legacy_json_fallback {
                migrate_json_snapshots(data_dir, &db_path)?;
            } else if legacy.is_file() {
                migrate_legacy_history_db(data_dir, &db_path)?;
            } else {
                migrate_json_snapshots(data_dir, &db_path)?;
            }
            let mut connection = Connection::open(&db_path).map_err(sqlite_error)?;
            if let Err(error) = crate::sqlite_maintenance::configure_local_sqlite(&connection)
                .map_err(sqlite_error)
                .and_then(|_| ensure_schema(&mut connection))
            {
                drop(connection);
                let _ = fs::remove_file(&db_path);
                return Err(error);
            }
            if legacy_json_fallback {
                let _ = fs::remove_file(legacy_json_fallback_path(data_dir));
            }
            Ok(connection)
        }
        Err(error) => Err(io_error(error)),
    }
}

struct MigrationLock {
    _file: fs::File,
}

impl MigrationLock {
    fn try_acquire(data_dir: &Path) -> Result<Option<Self>> {
        use std::os::fd::AsRawFd;
        let path = data_dir.join("local_state.sqlite3.migration.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(io_error)?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let error = io::Error::last_os_error();
        let lock_busy = matches!(error.raw_os_error(), Some(code)
            if code == libc::EWOULDBLOCK || code == libc::EAGAIN);
        if lock_busy {
            Ok(None)
        } else {
            Err(io_error(error))
        }
    }

    fn acquire(data_dir: &Path) -> Result<Self> {
        loop {
            if let Some(lock) = Self::try_acquire(data_dir)? {
                return Ok(lock);
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

fn migrate_legacy_history_db(data_dir: &Path, db_path: &Path) -> Result<()> {
    let legacy_path = data_dir.join(LEGACY_SQLITE_FILE);
    let legacy = Connection::open_with_flags(&legacy_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(sqlite_error)?;
    let has_table = legacy
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'history_snapshots'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(sqlite_error)?
        .is_some();
    if !has_table {
        return Err(LocalStateError(
            "legacy history SQLite is missing history_snapshots".into(),
        ));
    }
    let mut statement = legacy
        .prepare("SELECT key, payload FROM history_snapshots ORDER BY key")
        .map_err(sqlite_error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(sqlite_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sqlite_error)?;

    let staging_path = data_dir.join(SQLITE_STAGING_FILE);
    if staging_path.exists() {
        fs::remove_file(&staging_path).map_err(io_error)?;
    }
    let result = (|| {
        let mut staging = Connection::open(&staging_path).map_err(sqlite_error)?;
        staging
            .pragma_update(None, "auto_vacuum", "INCREMENTAL")
            .map_err(sqlite_error)?;
        ensure_schema(&mut staging)?;
        let transaction = staging.transaction().map_err(sqlite_error)?;
        for (key, payload) in &rows {
            if key == REPOSITORY_REPLICA_KEY {
                continue;
            }
            if key == MESH_TELEMETRY_KEY {
                let telemetry_path = data_dir.join("mesh").join("telemetry.json");
                if !telemetry_path.exists() {
                    write_json(telemetry_path, payload)?;
                }
            }
            transaction
                .execute(
                    "INSERT INTO local_snapshots (key, payload, updated_at) VALUES (?1, ?2, ?3)",
                    params![key, payload, unix_seconds(SystemTime::now())],
                )
                .map_err(sqlite_error)?;
        }
        for source in SOURCES {
            if source.path(data_dir).exists() {
                write_meta_i64(&transaction, &migrated_meta_key(source.key), 1)?;
            }
        }
        write_meta_i64(
            &transaction,
            MIGRATION_COMPLETED_KEY,
            unix_seconds(SystemTime::now()),
        )?;
        transaction.commit().map_err(sqlite_error)?;
        drop(staging);
        fs::rename(&staging_path, db_path).map_err(io_error)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staging_path);
    }
    result
}

fn migrate_json_snapshots(data_dir: &Path, db_path: &Path) -> Result<()> {
    let staging_path = data_dir.join(SQLITE_STAGING_FILE);
    if staging_path.exists() {
        fs::remove_file(&staging_path).map_err(io_error)?;
    }

    let result = (|| {
        let mut connection = Connection::open(&staging_path).map_err(sqlite_error)?;
        connection
            .pragma_update(None, "auto_vacuum", "INCREMENTAL")
            .map_err(sqlite_error)?;
        ensure_schema(&mut connection)?;
        let transaction = connection.transaction().map_err(sqlite_error)?;
        for source in SOURCES {
            let path = source.path(data_dir);
            if !path.exists() {
                continue;
            }
            let payload = fs::read(&path).map_err(io_error)?;
            transaction
                .execute(
                    "INSERT INTO local_snapshots (key, payload, updated_at) VALUES (?1, ?2, ?3)",
                    params![source.key, payload, unix_seconds(SystemTime::now())],
                )
                .map_err(sqlite_error)?;
            write_meta_i64(&transaction, &migrated_meta_key(source.key), 1)?;
        }
        write_meta_i64(
            &transaction,
            MIGRATION_COMPLETED_KEY,
            unix_seconds(SystemTime::now()),
        )?;
        transaction.commit().map_err(sqlite_error)?;
        drop(connection);
        fs::rename(&staging_path, db_path).map_err(io_error)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&staging_path);
    }
    result
}

fn ensure_schema(connection: &mut Connection) -> Result<()> {
    connection
        .execute_batch(
            "
            CREATE TABLE IF NOT EXISTS local_snapshots (
                key TEXT PRIMARY KEY NOT NULL,
                payload BLOB NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_storage_meta (
                key TEXT PRIMARY KEY NOT NULL,
                value INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS node_history_deletion_guard (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                version INTEGER NOT NULL, digest BLOB NOT NULL
            );
            ",
        )
        .map_err(sqlite_error)
}

fn read_meta_i64(connection: &Connection, key: &str) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT value FROM local_storage_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)
}

fn write_meta_i64(connection: &Connection, key: &str, value: i64) -> Result<()> {
    connection
        .execute(
            "INSERT INTO local_storage_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map(|_| ())
        .map_err(sqlite_error)
}

fn sqlite_connection(backend: &mut Backend) -> Result<Option<&mut Connection>> {
    match backend {
        Backend::Sqlite(connection) => Ok(Some(connection)),
        Backend::Json => Ok(None),
        Backend::Unavailable(error) => Err(error.clone()),
    }
}

fn read_sqlite(connection: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    connection
        .query_row(
            "SELECT payload FROM local_snapshots WHERE key = ?1",
            [key],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(sqlite_error)
}

fn read_legacy_sqlite(connection: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    connection
        .query_row(
            "SELECT payload FROM history_snapshots WHERE key = ?1",
            [key],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(sqlite_error)
}

fn write_sqlite(
    connection: &mut Connection,
    data_dir: &Path,
    key: &str,
    payload: &[u8],
) -> Result<()> {
    let transaction = connection.transaction().map_err(sqlite_error)?;
    write_snapshot(&transaction, key, payload)?;
    transaction.commit().map_err(sqlite_error)?;
    let _ = crate::sqlite_maintenance::maintain_local_sqlite(
        connection,
        data_dir,
        crate::sqlite_maintenance::INCREMENTAL_VACUUM_PAGES,
        false,
    );
    Ok(())
}

fn write_snapshot(
    transaction: &rusqlite::Transaction<'_>,
    key: &str,
    payload: &[u8],
) -> Result<()> {
    transaction
        .execute(
            "
            INSERT INTO local_snapshots (key, payload, updated_at) VALUES (?1, ?2, ?3)
            ON CONFLICT(key) DO UPDATE SET
                payload = excluded.payload,
                updated_at = excluded.updated_at
            ",
            params![key, payload, unix_seconds(SystemTime::now())],
        )
        .map(|_| ())
        .map_err(sqlite_error)
}

fn switch_to_json(backend: &mut Backend, data_dir: &Path) -> bool {
    let Backend::Sqlite(connection) = backend else {
        return false;
    };
    if let Err(error) = clear_json_fallback_marker(data_dir) {
        warn!(error = %error, "cannot clear stale JSON state fallback marker");
        return false;
    }
    for source in SOURCES {
        match read_sqlite(connection, source.key) {
            Ok(Some(payload)) => {
                if let Err(error) = write_json(source.path(data_dir), &payload) {
                    warn!(
                        error = %error,
                        key = source.key,
                        "restore JSON snapshot after SQLite failure"
                    );
                    return false;
                }
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    error = %error,
                    key = source.key,
                    "read SQLite snapshot while restoring JSON fallback"
                );
                return false;
            }
        }
    }
    if let Err(error) = mark_json_fallback(data_dir) {
        warn!(error = %error, "record persistent JSON state fallback");
        return false;
    }
    *backend = Backend::Json;
    true
}

fn source_path(data_dir: &Path, key: &str) -> PathBuf {
    SOURCES
        .iter()
        .find(|source| source.key == key)
        .map(|source| source.path(data_dir))
        .unwrap_or_else(|| data_dir.join(format!("{key}.json")))
}

fn read_json(path: PathBuf) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(payload) => Ok(Some(payload)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

fn write_json(path: PathBuf, payload: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    write_atomic_file(&path, payload)
}

fn mark_json_fallback(data_dir: &Path) -> Result<()> {
    write_atomic_file(&json_fallback_path(data_dir), b"json-fallback\n")
}

fn clear_json_fallback_marker(data_dir: &Path) -> Result<()> {
    match fs::remove_file(json_fallback_path(data_dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn write_atomic_file(path: &Path, payload: &[u8]) -> Result<()> {
    let temporary = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .ok_or_else(|| io_error(io::Error::other("state snapshot has no filename")))?
            .to_string_lossy()
    ));
    {
        let mut file = fs::File::create(&temporary).map_err(io_error)?;
        file.write_all(payload).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
    }
    fs::rename(temporary, path).map_err(io_error)
}

fn unix_seconds(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .try_into()
        .unwrap_or(i64::MAX)
}

fn io_error(error: io::Error) -> LocalStateError {
    LocalStateError(error.to_string())
}

fn sqlite_error(error: rusqlite::Error) -> LocalStateError {
    LocalStateError(error.to_string())
}

#[cfg(test)]
mod tests;
