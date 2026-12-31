use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::Connection;

pub(crate) const CHECKPOINT_PAGES: u32 = 256;
pub(crate) const RETAINED_JOURNAL_BYTES: i64 = 1024 * 1024;
pub(crate) const INCREMENTAL_VACUUM_PAGES: u32 = 64;
pub(crate) const DRAIN_VACUUM_PAGES: u32 = 512;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const AUTO_VACUUM_NONE: i64 = 0;
const AUTO_VACUUM_INCREMENTAL: i64 = 2;
const COMPACT_MAX_LIVE_BYTES: u64 = 32 * 1024 * 1024;
const COMPACT_SAFETY_RESERVE_BYTES: u64 = 32 * 1024 * 1024;
const COMPACT_LIVE_MULTIPLIER: u64 = 3;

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

/// Reclaims up to `pages` free pages via `PRAGMA incremental_vacuum(pages)`.
///
/// Returns `true` when free pages still remain after draining this bounded budget.
pub(crate) fn reclaim_free_pages(
    connection: &Connection,
    pages: u32,
) -> Result<bool, rusqlite::Error> {
    // SQLite treats `PRAGMA incremental_vacuum(0)` as unbounded.
    if pages == 0 {
        return Ok(false);
    }
    let auto_vacuum: i64 = connection.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if auto_vacuum != AUTO_VACUUM_INCREMENTAL {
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

pub(crate) fn available_bytes(path: &Path) -> io::Result<u64> {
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

fn sqlite_temp_dir() -> PathBuf {
    for key in ["SQLITE_TMPDIR", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key)
            && !value.is_empty()
        {
            let path = PathBuf::from(value);
            if path.is_dir() {
                return path;
            }
        }
    }
    std::env::temp_dir()
}

pub(crate) fn compact_allowed_for_space(live_bytes: u64, data_avail: u64, temp_avail: u64) -> bool {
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
pub(crate) fn maybe_enable_incremental_vacuum(
    connection: &Connection,
    data_dir: &Path,
) -> Result<bool, rusqlite::Error> {
    let auto_vacuum: i64 = connection.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if auto_vacuum != AUTO_VACUUM_NONE {
        return Ok(false);
    }
    let page_size: i64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let page_count: i64 = connection.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let freelist_count: i64 =
        connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let live_pages = page_count.saturating_sub(freelist_count).max(0) as u64;
    let live_bytes = live_pages.saturating_mul(page_size.max(0) as u64);
    let data_avail = match available_bytes(data_dir) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(%error, "skipping legacy SQLite compaction; data dir statvfs failed");
            return Ok(false);
        }
    };
    let temp_dir = sqlite_temp_dir();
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
pub(crate) fn maintain_local_sqlite(connection: &Connection, data_dir: &Path) -> bool {
    maintain_local_sqlite_best_effort(connection, data_dir, INCREMENTAL_VACUUM_PAGES, true)
}

/// Same as [`maintain_local_sqlite`], deriving the directory from the SQLite connection path.
pub(crate) fn maintain_local_sqlite_conn(connection: &Connection) -> bool {
    let Some(data_dir) = connection
        .path()
        .map(Path::new)
        .and_then(Path::parent)
        .filter(|path| !path.as_os_str().is_empty())
    else {
        return false;
    };
    maintain_local_sqlite(connection, data_dir)
}

/// Runs post-commit incremental reclamation or guarded legacy conversion without failing callers.
pub(crate) fn maintain_local_sqlite_best_effort(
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
        match reclaim_free_pages(connection, pages) {
            Ok(more) => more,
            Err(error) => {
                tracing::warn!(%error, "deferred local SQLite incremental vacuum");
                false
            }
        }
    } else if auto_vacuum == AUTO_VACUUM_NONE && allow_legacy_compact {
        if let Err(error) = maybe_enable_incremental_vacuum(connection, data_dir) {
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
    use chrono::TimeZone;
    use std::collections::BTreeMap;

    use crate::tcp_connection_history::{
        ConnectionClass, FullSiteMinuteSample, TcpConnectionHistoryStore,
    };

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
        assert_eq!(checkpoint, i64::from(CHECKPOINT_PAGES));
        assert_eq!(journal_limit, RETAINED_JOURNAL_BYTES);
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
        assert!(!reclaim_free_pages(&conn, 0).unwrap());
        assert_eq!(free(), before);
        assert!(reclaim_free_pages(&conn, INCREMENTAL_VACUUM_PAGES).unwrap());
        assert_eq!(before - free(), INCREMENTAL_VACUUM_PAGES);

        let none_conn = Connection::open_in_memory().unwrap();
        none_conn
            .execute_batch(
                "CREATE TABLE fixture(payload BLOB NOT NULL);
                 INSERT INTO fixture VALUES(zeroblob(262144));
                 DELETE FROM fixture;",
            )
            .unwrap();
        assert!(!reclaim_free_pages(&none_conn, INCREMENTAL_VACUUM_PAGES).unwrap());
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
        assert!(maybe_enable_incremental_vacuum(&conn, dir.path()).unwrap());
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
        assert!(!compact_allowed_for_space(48 * mib, 500 * mib, 500 * mib));
        assert!(!compact_allowed_for_space(10 * mib, 61 * mib, 200 * mib));
        assert!(!compact_allowed_for_space(10 * mib, 200 * mib, 61 * mib));
        assert!(compact_allowed_for_space(5 * mib, 125 * mib, 125 * mib));
        assert!(!compact_allowed_for_space(49 * mib, 125 * mib, 125 * mib));
    }

    #[test]
    fn tcp_connection_history_store_uses_incremental_vacuum_and_converts_legacy() {
        let fresh_dir = tempfile::tempdir().unwrap();
        let _store = TcpConnectionHistoryStore::open(fresh_dir.path()).unwrap();
        let fresh_conn =
            Connection::open(fresh_dir.path().join("tcp_connections.sqlite3")).unwrap();
        assert_eq!(
            fresh_conn
                .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            AUTO_VACUUM_INCREMENTAL
        );
        assert_eq!(
            fresh_conn
                .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                .unwrap()
                .to_ascii_lowercase(),
            "wal"
        );
        drop(fresh_conn);

        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy_path = legacy_dir.path().join("tcp_connections.sqlite3");
        let legacy_conn = Connection::open(&legacy_path).unwrap();
        legacy_conn
            .execute_batch("CREATE TABLE legacy_marker(id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(legacy_conn);

        let mut legacy_store = TcpConnectionHistoryStore::open(legacy_dir.path()).unwrap();
        let mut counts = BTreeMap::new();
        counts.insert((ConnectionClass::Inbound, "ep-1".to_owned()), 2);
        let sample =
            FullSiteMinuteSample::new(counts, false, false, vec![ConnectionClass::Inbound]);
        let minute = chrono::Utc
            .with_ymd_and_hms(2026, 12, 30, 12, 0, 0)
            .unwrap();
        legacy_store
            .record_minute("node-1", minute, &sample)
            .unwrap();
        drop(legacy_store);

        let check = Connection::open(&legacy_path).unwrap();
        assert_eq!(
            check
                .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            AUTO_VACUUM_INCREMENTAL
        );
    }
}
