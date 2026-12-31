use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::Connection;

const CHECKPOINT_PAGES: u32 = 256;
const RETAINED_JOURNAL_BYTES: i64 = 1024 * 1024;
pub(crate) const INCREMENTAL_VACUUM_PAGES: u32 = 64;
pub(crate) const DRAIN_VACUUM_PAGES: u32 = 512;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const AUTO_VACUUM_NONE: i64 = 0;
const AUTO_VACUUM_INCREMENTAL: i64 = 2;
const COMPACT_MAX_LIVE_BYTES: u64 = 32 * 1024 * 1024;
const COMPACT_SAFETY_RESERVE_BYTES: u64 = 32 * 1024 * 1024;
const COMPACT_LIVE_MULTIPLIER: u64 = 3;
const SQLITE_UNIX_TEMP_FALLBACKS: [&str; 4] = ["/var/tmp", "/usr/tmp", "/tmp", "."];

/// Applies bounded WAL and incremental-vacuum defaults to a node-local SQLite store.
///
/// New databases must set `auto_vacuum = INCREMENTAL` before any page is allocated
/// (including the page initialized by `journal_mode = WAL`).
pub(crate) fn configure_local_sqlite(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    let page_count: i64 = connection.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    if page_count == 0 {
        connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "wal_autocheckpoint", CHECKPOINT_PAGES)?;
    connection.pragma_update(None, "journal_size_limit", RETAINED_JOURNAL_BYTES)?;
    Ok(())
}

/// Reclaims up to `pages` free pages on an `INCREMENTAL` database via `PRAGMA incremental_vacuum`.
///
/// Returns `true` when free pages still remain after draining this bounded budget.
fn reclaim_free_pages_incremental(
    connection: &Connection,
    pages: u32,
) -> Result<bool, rusqlite::Error> {
    // SQLite treats `PRAGMA incremental_vacuum(0)` as unbounded.
    if pages == 0 {
        return Ok(false);
    }
    let free_pages: i64 = connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    if free_pages <= 0 {
        return Ok(false);
    }
    let mut statement = connection.prepare(&format!("PRAGMA incremental_vacuum({pages})"))?;
    let mut rows = statement.query([])?;
    // Drain every row so SQLite releases the whole page budget instead of only one page.
    while rows.next()?.is_some() {}
    drop(rows);
    drop(statement);
    let remaining: i64 = connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    Ok(remaining > 0)
}

fn available_bytes(path: &Path) -> io::Result<u64> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sqlite path contains NUL"))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let result = unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    #[cfg(target_os = "macos")]
    let available_blocks = u64::from(stats.f_bavail);
    #[cfg(not(target_os = "macos"))]
    let available_blocks = stats.f_bavail;
    Ok(available_blocks.saturating_mul(stats.f_frsize))
}

fn is_writable_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

fn sqlite_temp_dir_from(env_dirs: &[PathBuf], fallbacks: &[&Path]) -> Option<PathBuf> {
    env_dirs
        .iter()
        .map(PathBuf::as_path)
        .chain(fallbacks.iter().copied())
        .find(|path| is_writable_dir(path))
        .map(Path::to_path_buf)
}

fn sqlite_env_temp_dirs(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    ["SQLITE_TMPDIR", "TMPDIR"]
        .into_iter()
        .filter_map(lookup)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn sqlite_temp_dir() -> Option<PathBuf> {
    let env_dirs = sqlite_env_temp_dirs(|key| std::env::var_os(key));
    let fallbacks = SQLITE_UNIX_TEMP_FALLBACKS.map(Path::new);
    sqlite_temp_dir_from(&env_dirs, &fallbacks)
}

fn compact_allowed_for_space(live_bytes: u64, data_avail: u64, temp_avail: u64) -> bool {
    if live_bytes > COMPACT_MAX_LIVE_BYTES {
        return false;
    }
    let required = live_bytes
        .saturating_mul(COMPACT_LIVE_MULTIPLIER)
        .saturating_add(COMPACT_SAFETY_RESERVE_BYTES);
    data_avail >= required && temp_avail >= required
}

/// Converts a legacy `auto_vacuum = NONE` database to `INCREMENTAL` when free space permits.
///
/// Fails closed (returns `Ok(false)`) when the live footprint is too large or either the data
/// directory or SQLite temporary directory lacks comfortable headroom for `VACUUM`.
fn maybe_enable_incremental_vacuum_none(
    connection: &Connection,
    data_dir: &Path,
) -> Result<bool, rusqlite::Error> {
    let page_size: i64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let page_count: i64 = connection.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let freelist_count: i64 =
        connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let live_pages = page_count.saturating_sub(freelist_count).max(0) as u64;
    let live_bytes = live_pages.saturating_mul(page_size.max(0) as u64);
    if live_bytes > COMPACT_MAX_LIVE_BYTES {
        tracing::debug!(
            live_bytes,
            max_live_bytes = COMPACT_MAX_LIVE_BYTES,
            "skipping legacy SQLite compaction; live footprint exceeds automatic VACUUM limit"
        );
        return Ok(false);
    }
    let data_avail = match available_bytes(data_dir) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(%error, "skipping legacy SQLite compaction; data dir statvfs failed");
            return Ok(false);
        }
    };
    let Some(temp_dir) = sqlite_temp_dir() else {
        tracing::debug!("skipping legacy SQLite compaction; no writable temp dir found");
        return Ok(false);
    };
    let temp_avail = match available_bytes(&temp_dir) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(%error, "skipping legacy SQLite compaction; temp dir statvfs failed");
            return Ok(false);
        }
    };
    if !compact_allowed_for_space(live_bytes, data_avail, temp_avail) {
        tracing::debug!(
            live_bytes,
            data_avail,
            temp_avail,
            "skipping legacy SQLite compaction due to insufficient free space"
        );
        return Ok(false);
    }
    connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    connection.execute_batch("VACUUM;")?;
    let after_pages: i64 = connection.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    tracing::info!(
        before_pages = page_count,
        after_pages,
        "enabled incremental auto_vacuum on local SQLite database"
    );
    Ok(true)
}

/// Runs post-commit incremental reclamation or guarded legacy conversion without failing callers.
///
/// Returns `true` when an `INCREMENTAL` database still has free pages remaining after the bounded
/// reclaim budget.
pub(crate) fn maintain_local_sqlite(
    connection: &Connection,
    data_dir: &Path,
    pages: u32,
    allow_legacy_compact: bool,
) -> bool {
    let auto_vacuum =
        match connection.query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0)) {
            Ok(mode) => mode,
            Err(error) => {
                tracing::warn!(%error, "failed to inspect local SQLite auto_vacuum mode");
                return false;
            }
        };
    if auto_vacuum == AUTO_VACUUM_INCREMENTAL {
        match reclaim_free_pages_incremental(connection, pages) {
            Ok(more) => more,
            Err(error) => {
                tracing::warn!(%error, "deferred local SQLite incremental vacuum");
                false
            }
        }
    } else if auto_vacuum == AUTO_VACUUM_NONE && allow_legacy_compact {
        if let Err(error) = maybe_enable_incremental_vacuum_none(connection, data_dir) {
            tracing::warn!(%error, "deferred legacy local SQLite auto_vacuum conversion");
        }
        false
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wal_bytes(dir: &Path, file: &str) -> u64 {
        std::fs::metadata(dir.join(format!("{file}-wal")))
            .map(|meta| meta.len())
            .unwrap_or_default()
    }

    #[test]
    fn configure_local_sqlite_sets_incremental_vacuum_and_journal_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.sqlite3");
        let conn = Connection::open(&path).unwrap();
        configure_local_sqlite(&conn).unwrap();
        let auto_vacuum: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        let checkpoint: i64 = conn
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .unwrap();
        let journal_limit: i64 = conn
            .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(auto_vacuum, AUTO_VACUUM_INCREMENTAL);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(checkpoint, 256);
        assert_eq!(journal_limit, 1024 * 1024);
    }

    #[test]
    fn reclaim_free_pages_respects_budget_zero_and_none_mode() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             CREATE TABLE fixture(payload BLOB NOT NULL);
             INSERT INTO fixture VALUES(zeroblob(4194304));
             DELETE FROM fixture;",
        )
        .unwrap();
        let free = || -> u32 {
            conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))
                .unwrap()
        };
        let before = free();
        assert!(before > INCREMENTAL_VACUUM_PAGES * 2);
        assert!(!reclaim_free_pages_incremental(&conn, 0).unwrap());
        assert_eq!(free(), before);
        assert!(reclaim_free_pages_incremental(&conn, INCREMENTAL_VACUUM_PAGES).unwrap());
        assert_eq!(before - free(), INCREMENTAL_VACUUM_PAGES);

        let none_conn = Connection::open_in_memory().unwrap();
        none_conn
            .execute_batch(
                "CREATE TABLE fixture(payload BLOB NOT NULL);
                 INSERT INTO fixture VALUES(zeroblob(262144));
                 DELETE FROM fixture;",
            )
            .unwrap();
        let none_before: u32 = none_conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert!(none_before > 0);
        assert!(!maintain_local_sqlite(
            &none_conn,
            Path::new("."),
            INCREMENTAL_VACUUM_PAGES,
            false
        ));
        let none_after: u32 = none_conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(none_after, none_before);
    }

    #[test]
    fn maybe_enable_incremental_vacuum_converts_legacy_db_and_shrinks_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite3");
        let mut conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY, payload BLOB NOT NULL);")
            .unwrap();
        let tx = conn.transaction().unwrap();
        let payload = vec![0xABu8; 4096];
        for _ in 0..3000 {
            tx.execute("INSERT INTO items(payload) VALUES(?1)", [&payload])
                .unwrap();
        }
        tx.commit().unwrap();
        conn.execute("DELETE FROM items WHERE id > 600", [])
            .unwrap();
        drop(conn);

        let before_bytes = std::fs::metadata(&path).unwrap().len();
        let conn = Connection::open(&path).unwrap();
        configure_local_sqlite(&conn).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            AUTO_VACUUM_NONE
        );
        assert!(!maintain_local_sqlite(
            &conn,
            dir.path(),
            INCREMENTAL_VACUUM_PAGES,
            true
        ));
        assert_eq!(
            conn.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            AUTO_VACUUM_INCREMENTAL
        );
        let live_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(live_rows, 600);
        drop(conn);

        let after_bytes = std::fs::metadata(&path).unwrap().len();
        assert!(
            after_bytes < before_bytes / 2,
            "expected compaction: before={before_bytes}, after={after_bytes}"
        );
    }

    #[test]
    fn compact_allowed_for_space_guards_small_disks_and_large_live_sets() {
        let mib = 1024 * 1024;
        assert!(compact_allowed_for_space(32 * mib, 128 * mib, 128 * mib));
        assert!(!compact_allowed_for_space(
            32 * mib + 1,
            500 * mib,
            500 * mib
        ));
        assert!(!compact_allowed_for_space(
            10 * mib,
            62 * mib - 1,
            200 * mib
        ));
        assert!(!compact_allowed_for_space(
            10 * mib,
            200 * mib,
            62 * mib - 1
        ));
        assert!(compact_allowed_for_space(10 * mib, 62 * mib, 62 * mib));
    }

    #[test]
    fn maybe_enable_incremental_vacuum_fails_closed_when_data_dir_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite3");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(conn);

        let conn = Connection::open(&path).unwrap();
        configure_local_sqlite(&conn).unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(!maintain_local_sqlite(
            &conn,
            &missing,
            INCREMENTAL_VACUUM_PAGES,
            true
        ));
        assert_eq!(
            conn.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            AUTO_VACUUM_NONE
        );
    }

    #[test]
    fn sqlite_temp_dir_follows_unix_priority_and_requires_writable_dir() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let regular_file = root.path().join("not-a-dir");
        std::fs::write(&regular_file, b"x").unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let env_dirs = sqlite_env_temp_dirs(|key| match key {
            "SQLITE_TMPDIR" => Some(first.path().as_os_str().to_owned()),
            "TMPDIR" => Some(second.path().as_os_str().to_owned()),
            _ => None,
        });
        assert_eq!(env_dirs, vec![first.path(), second.path()]);
        let empty_filtered = sqlite_env_temp_dirs(|key| match key {
            "SQLITE_TMPDIR" => Some(std::ffi::OsString::new()),
            "TMPDIR" => Some(second.path().as_os_str().to_owned()),
            _ => None,
        });
        assert_eq!(empty_filtered, vec![second.path()]);

        let selected = sqlite_temp_dir_from(
            &[missing.clone(), regular_file.clone(), first.path().into()],
            &[second.path()],
        );
        assert_eq!(selected.as_deref(), Some(first.path()));

        if unsafe { libc::geteuid() != 0 } {
            let readonly = root.path().join("readonly");
            std::fs::create_dir(&readonly).unwrap();
            std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555)).unwrap();
            let fallback = sqlite_temp_dir_from(
                &[missing.clone()],
                &[missing.as_path(), readonly.as_path(), second.path()],
            );
            assert_eq!(fallback.as_deref(), Some(second.path()));
            std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let none = sqlite_temp_dir_from(&[missing.clone()], &[&missing, &regular_file]);
        assert!(none.is_none());
    }

    #[test]
    fn wal_retention_truncates_wal_and_preserves_pinned_reader() {
        let dir = tempfile::tempdir().unwrap();
        let file = "wal_test.sqlite3";
        let path = dir.path().join(file);
        let conn = Connection::open(&path).unwrap();
        configure_local_sqlite(&conn).unwrap();
        conn.execute_batch("CREATE TABLE kv(key TEXT PRIMARY KEY, payload BLOB NOT NULL);")
            .unwrap();
        conn.execute(
            "INSERT INTO kv(key, payload) VALUES('k', ?1)",
            [b"before".as_slice()],
        )
        .unwrap();

        let reader =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let old: Vec<u8> = reader
            .query_row("SELECT payload FROM kv WHERE key = 'k'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old, b"before");

        let large = vec![9u8; 8 * 1024 * 1024];
        conn.execute(
            "INSERT OR REPLACE INTO kv(key, payload) VALUES('k', ?1)",
            [&large],
        )
        .unwrap();
        assert!(wal_bytes(dir.path(), file) > 1024 * 1024);
        let still_old: Vec<u8> = reader
            .query_row("SELECT payload FROM kv WHERE key = 'k'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(still_old, b"before");

        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        conn.execute(
            "INSERT OR REPLACE INTO kv(key, payload) VALUES('k', ?1)",
            [b"small".as_slice()],
        )
        .unwrap();
        for index in 0..4 {
            conn.execute(
                "INSERT OR REPLACE INTO kv(key, payload) VALUES('u', ?1)",
                [format!("u-{index}").as_bytes()],
            )
            .unwrap();
        }
        assert!(wal_bytes(dir.path(), file) <= 1024 * 1024);
        let latest: Vec<u8> = conn
            .query_row("SELECT payload FROM kv WHERE key = 'k'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(latest, b"small");
    }
}
