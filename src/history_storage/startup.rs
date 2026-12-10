use super::*;
use std::os::fd::AsRawFd;

/// How long startup waits for a concurrent writer before giving up on schema preparation.
const STARTUP_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) const EXTERNAL_REPOSITORY_STARTUP_FAILURE: &str =
    "external repository history startup preparation failed: ";

fn configure_runtime(connection: &Connection) -> Result<()> {
    // Startup runs schema preparation, which may have to build an index on a large retained
    // history. Without a busy timeout every concurrent writer makes preparation fail outright
    // instead of waiting, and a failed preparation leaves storage unavailable on an otherwise
    // healthy database.
    connection
        .busy_timeout(STARTUP_BUSY_TIMEOUT)
        .map_err(sqlite_error)?;
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(sqlite_error)?;
    connection
        .pragma_update(None, "wal_autocheckpoint", CHECKPOINT_PAGES)
        .map_err(sqlite_error)?;
    // SQLite truncates only safely reusable allocation at WAL reset, preserving
    // active frames and pinned readers. Autocheckpoint alone retains the peak size.
    connection
        .pragma_update(None, "journal_size_limit", RETAINED_JOURNAL_BYTES)
        .map_err(sqlite_error)?;
    connection
        .pragma_update(None, "cache_size", -1024_i64)
        .map_err(sqlite_error)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HistoryStorageMode {
    Sqlite,
    DegradedJson,
    Unavailable,
}

pub(super) fn sqlite_connection(backend: &mut Backend) -> Result<Option<&mut Connection>> {
    match backend {
        Backend::Sqlite(connection) => Ok(Some(connection)),
        Backend::Json => Ok(None),
        Backend::Unavailable(error) => Err(error.clone()),
    }
}

pub(super) fn open_backend(data_dir: &Path) -> Backend {
    let db_path = data_dir.join(SQLITE_FILE);
    match fs::metadata(&db_path) {
        Ok(metadata) => match open_sqlite(data_dir) {
            Ok(connection) => match repository_history_is_external(&connection) {
                Ok(true) => Backend::Sqlite(connection),
                Ok(false) if json_fallback_path(data_dir).exists() => Backend::Json,
                Ok(false) => Backend::Sqlite(connection),
                Err(error) => {
                    let marker_error = format!("cannot inspect repository history marker: {error}");
                    let error = HistoryStorageError(format!(
                        "{EXTERNAL_REPOSITORY_STARTUP_FAILURE}{marker_error}"
                    ));
                    warn!(
                        error = %error,
                        path = %db_path.display(),
                        history_storage_mode = "unavailable",
                        "cannot inspect repository history marker; refusing JSON fallback"
                    );
                    Backend::Unavailable(error)
                }
            },
            Err(error) if metadata.is_file() => {
                let error = if is_external_repository_startup_failure(&error) {
                    error
                } else {
                    HistoryStorageError(format!("{EXTERNAL_REPOSITORY_STARTUP_FAILURE}{error}"))
                };
                warn!(
                    error = %error,
                    path = %db_path.display(),
                    history_storage_mode = "unavailable",
                    "existing history SQLite failed startup preparation; refusing JSON fallback"
                );
                Backend::Unavailable(error)
            }
            Err(error) => {
                warn!(
                    error = %error,
                    path = %db_path.display(),
                    history_storage_mode = "degraded_json",
                    "history storage degraded; continuing with JSON snapshots"
                );
                Backend::Json
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if json_fallback_path(data_dir).exists() {
                Backend::Json
            } else {
                match open_sqlite(data_dir) {
                    Ok(connection) => Backend::Sqlite(connection),
                    Err(error) if is_external_repository_startup_failure(&error) => {
                        warn!(
                            error = %error,
                            path = %db_path.display(),
                            history_storage_mode = "unavailable",
                            "published history SQLite failed startup preparation; refusing JSON \
                             fallback"
                        );
                        Backend::Unavailable(error)
                    }
                    Err(error) => {
                        warn!(
                            error = %error,
                            path = %db_path.display(),
                            history_storage_mode = "degraded_json",
                            "history storage degraded; continuing with JSON snapshots"
                        );
                        Backend::Json
                    }
                }
            }
        }
        Err(error) => {
            let error = HistoryStorageError(format!(
                "{EXTERNAL_REPOSITORY_STARTUP_FAILURE}cannot inspect existing history SQLite: {}",
                io_error(error)
            ));
            warn!(
                error = %error,
                path = %db_path.display(),
                history_storage_mode = "unavailable",
                "cannot inspect existing history SQLite; refusing JSON fallback"
            );
            Backend::Unavailable(error)
        }
    }
}

pub(super) fn open_sqlite(data_dir: &Path) -> Result<Connection> {
    fs::create_dir_all(data_dir).map_err(io_error)?;
    let db_path = data_dir.join(SQLITE_FILE);
    match fs::metadata(&db_path) {
        Ok(metadata) if metadata.is_file() => {
            let mut connection = Connection::open(&db_path)
                .map_err(|error| external_startup_error(sqlite_error(error)))?;
            if let Err(error) =
                configure_runtime(&connection).and_then(|()| ensure_schema(&mut connection))
            {
                warn!(
                    error = %error,
                    path = %db_path.display(),
                    history_storage_mode = "unavailable",
                    "preserving existing SQLite repository history after startup \
                     preparation failure"
                );
                return Err(external_startup_error(error));
            }
            return Ok(connection);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let _migration_lock = MigrationLock::acquire(data_dir)?;
            match fs::metadata(&db_path) {
                Ok(_) => {
                    drop(_migration_lock);
                    return open_sqlite(data_dir);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(external_startup_error(HistoryStorageError(format!(
                        "cannot inspect history SQLite after acquiring migration lock: {}",
                        io_error(error)
                    ))));
                }
            }
            migrate_json_snapshots(data_dir, &db_path)?;
            #[cfg(test)]
            if take_post_publish_history_storage_failure_for_test() {
                return Err(external_startup_error(HistoryStorageError(
                    "injected post-publish history storage preparation failure".to_owned(),
                )));
            }
            let mut connection = Connection::open(db_path)
                .map_err(|error| external_startup_error(sqlite_error(error)))?;
            configure_runtime(&connection).map_err(external_startup_error)?;
            ensure_schema(&mut connection).map_err(external_startup_error)?;
            return Ok(connection);
        }
        Err(error) => {
            return Err(HistoryStorageError(format!(
                "{EXTERNAL_REPOSITORY_STARTUP_FAILURE}cannot inspect existing history SQLite: {}",
                io_error(error)
            )));
        }
    }

    // A non-file path (for example, a directory left by a failed migration) is not a durable
    // SQLite database. Let the normal JSON degradation path handle that legacy collision.
    let mut connection = Connection::open(&db_path).map_err(sqlite_error)?;
    configure_runtime(&connection)?;
    ensure_schema(&mut connection)?;
    Ok(connection)
}

fn external_startup_error(error: HistoryStorageError) -> HistoryStorageError {
    HistoryStorageError(format!("{EXTERNAL_REPOSITORY_STARTUP_FAILURE}{error}"))
}

struct MigrationLock {
    _file: fs::File,
}

impl MigrationLock {
    fn acquire(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("history.sqlite3.migration.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(io_error)?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Self { _file: file });
            }
            let error = io::Error::last_os_error();
            let lock_busy = matches!(error.raw_os_error(), Some(code)
                if code == libc::EWOULDBLOCK || code == libc::EAGAIN);
            if !lock_busy {
                return Err(io_error(error));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

pub(super) fn is_external_repository_startup_failure(error: &HistoryStorageError) -> bool {
    error.0.starts_with(EXTERNAL_REPOSITORY_STARTUP_FAILURE)
}

/// Read DesiredState for a compatibility check without opening the writable backend.
pub(crate) fn read_desired_state_for_downgrade(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    let path = data_dir.join(SQLITE_FILE);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() => {
            let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(sqlite_error)?;
            connection
                .busy_timeout(Duration::from_secs(2))
                .map_err(sqlite_error)?;
            if !json_fallback_path(data_dir)
                .try_exists()
                .map_err(io_error)?
                || repository_history_is_external(&connection)?
            {
                return read_sqlite(&connection, STATE_KEY);
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    read_json(source_path(data_dir, STATE_KEY))
}

pub(super) fn repository_history_is_external(connection: &Connection) -> Result<bool> {
    let Some(payload) = read_sqlite(connection, REPOSITORY_REPLICA_KEY)? else {
        return Ok(false);
    };
    let snapshot = serde_json::from_slice::<serde_json::Value>(&payload).map_err(|error| {
        HistoryStorageError(format!("invalid repository history snapshot: {error}"))
    })?;
    let Some(external_history) = snapshot.get("external_history") else {
        return Ok(false);
    };
    external_history.as_bool().ok_or_else(|| {
        HistoryStorageError("repository history external_history marker is not boolean".to_owned())
    })
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_SEGMENT_KEYSET_INDEX: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static FAIL_NEXT_POST_PUBLISH_HISTORY_STORAGE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    static FAIL_NEXT_REPOSITORY_HISTORY_COUNTS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn fail_next_segment_keyset_index_for_test() {
    FAIL_NEXT_SEGMENT_KEYSET_INDEX.with(|failure| failure.set(true));
}

#[cfg(test)]
pub(super) fn take_segment_keyset_index_failure_for_test() -> bool {
    FAIL_NEXT_SEGMENT_KEYSET_INDEX.with(|failure| failure.replace(false))
}

#[cfg(test)]
pub(super) fn fail_next_post_publish_history_storage_failure_for_test() {
    FAIL_NEXT_POST_PUBLISH_HISTORY_STORAGE.with(|failure| failure.set(true));
}

#[cfg(test)]
fn take_post_publish_history_storage_failure_for_test() -> bool {
    FAIL_NEXT_POST_PUBLISH_HISTORY_STORAGE.with(|failure| failure.replace(false))
}

#[cfg(test)]
pub(super) fn fail_next_repository_history_counts_for_test() {
    FAIL_NEXT_REPOSITORY_HISTORY_COUNTS.with(|failure| failure.set(true));
}

#[cfg(test)]
pub(super) fn take_repository_history_counts_failure_for_test() -> bool {
    FAIL_NEXT_REPOSITORY_HISTORY_COUNTS.with(|failure| failure.replace(false))
}
