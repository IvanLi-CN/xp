use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Serialize;
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};

/// WAL-index header version stored by SQLite in the `-shm` file.
const WAL_INDEX_VERSION: u32 = 3_007_000;
const WAL_INDEX_HEADER_BYTES: usize = 48;
/// Two index-header copies followed by the checkpoint info; `nBackfill` is at byte 96.
const WAL_INDEX_TOTAL_BYTES: usize = 136;
const WAL_CHECKPOINT_INFO_OFFSET: usize = 96;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const REPORT_EVERY_TICKS: u32 = 15;
pub(crate) const DIAGNOSTICS_FILE: &str = "sqlite-write-diagnostics.json";

#[derive(Clone, Copy, Debug)]
struct WalIndex {
    salt: [u32; 2],
    mx_frame: u32,
    n_backfill: u32,
    n_page: u32,
    page_size: u32,
}

/// Reads the committed-frame and backfill counters SQLite keeps in the WAL-index. This is
/// read-only: it never opens the database or takes a SQLite lock.
fn read_wal_index(shm: &Path) -> Option<WalIndex> {
    let mut file = fs::File::open(shm).ok()?;
    let mut header = [0u8; WAL_INDEX_TOTAL_BYTES];
    file.read_exact(&mut header).ok()?;
    for offset in [0usize, WAL_INDEX_HEADER_BYTES] {
        let head = &header[offset..offset + WAL_INDEX_HEADER_BYTES];
        let version = u32::from_ne_bytes(head[0..4].try_into().ok()?);
        if version != WAL_INDEX_VERSION || head[12] == 0 {
            continue;
        }
        let page_size = u16::from_ne_bytes(head[14..16].try_into().ok()?);
        let page_size = if page_size == 1 {
            65_536
        } else {
            u32::from(page_size)
        };
        return Some(WalIndex {
            salt: [
                u32::from_ne_bytes(head[32..36].try_into().ok()?),
                u32::from_ne_bytes(head[36..40].try_into().ok()?),
            ],
            mx_frame: u32::from_ne_bytes(head[16..20].try_into().ok()?),
            n_page: u32::from_ne_bytes(head[20..24].try_into().ok()?),
            n_backfill: u32::from_ne_bytes(
                header[WAL_CHECKPOINT_INFO_OFFSET..WAL_CHECKPOINT_INFO_OFFSET + 4]
                    .try_into()
                    .ok()?,
            ),
            page_size,
        });
    }
    None
}

fn frame_delta(previous: WalIndex, current: WalIndex) -> (u64, u64) {
    let reset = previous.salt != current.salt || current.mx_frame < previous.mx_frame;
    let appended = if reset {
        u64::from(current.mx_frame)
    } else {
        u64::from(current.mx_frame - previous.mx_frame)
    };
    let backfilled = if reset {
        u64::from(current.n_backfill)
    } else if current.n_backfill >= previous.n_backfill {
        u64::from(current.n_backfill - previous.n_backfill)
    } else {
        u64::from(current.n_backfill)
    };
    (appended, backfilled)
}

#[derive(Default)]
struct PendingWrite {
    frames_appended: u64,
    frames_backfilled: u64,
    bytes_appended: u64,
    bytes_backfilled: u64,
    cumulative_bytes: u64,
    db_pages: u32,
}

#[derive(Serialize)]
struct StoreReport {
    frames_appended: u64,
    bytes_appended: u64,
    frames_backfilled: u64,
    bytes_backfilled: u64,
    cumulative_bytes: u64,
    db_pages: u32,
}

#[derive(Default, Serialize)]
struct FileReport {
    changes: u64,
    size_bytes: u64,
    growth_bytes: u64,
}

#[derive(Serialize)]
struct WriteReport {
    schema_version: u32,
    generated_at_unix_ms: i64,
    window_seconds: u64,
    stores: BTreeMap<String, StoreReport>,
    files: BTreeMap<String, FileReport>,
}

fn write_report(data_dir: &Path, report: &WriteReport) -> anyhow::Result<()> {
    let path = data_dir.join(DIAGNOSTICS_FILE);
    let temporary = path.with_extension("json.tmp");
    let body = serde_json::to_vec(report)?;
    fs::write(&temporary, body)?;
    fs::rename(temporary, path)?;
    Ok(())
}

/// Samples per-store WAL append/backfill bytes and publishes a bounded JSON report. Gated by
/// `XP_SQLITE_WRITE_DIAGNOSTICS` so normal deployments keep the previous log and file volume.
pub(crate) fn spawn(data_dir: PathBuf) {
    if std::env::var_os("XP_SQLITE_WRITE_DIAGNOSTICS").is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut previous: BTreeMap<PathBuf, WalIndex> = BTreeMap::new();
        let mut pending: BTreeMap<String, PendingWrite> = BTreeMap::new();
        let mut previous_files: BTreeMap<&'static str, (std::time::SystemTime, u64)> =
            BTreeMap::new();
        let mut pending_files: BTreeMap<String, FileReport> = BTreeMap::new();
        let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut ticks = 0u32;
        loop {
            ticker.tick().await;
            ticks = ticks.wrapping_add(1);
            let Ok(entries) = fs::read_dir(&data_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(store) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix("-shm"))
                else {
                    continue;
                };
                let store = store.to_owned();
                let Some(current) = read_wal_index(&path) else {
                    continue;
                };
                let Some(prior) = previous.insert(path, current) else {
                    continue;
                };
                let (frames, backfilled) = frame_delta(prior, current);
                if frames == 0 && backfilled == 0 {
                    continue;
                }
                let page_size = u64::from(current.page_size);
                let entry = pending.entry(store).or_default();
                entry.frames_appended = entry.frames_appended.saturating_add(frames);
                entry.frames_backfilled = entry.frames_backfilled.saturating_add(backfilled);
                entry.bytes_appended = entry
                    .bytes_appended
                    .saturating_add(frames.saturating_mul(page_size));
                entry.bytes_backfilled = entry
                    .bytes_backfilled
                    .saturating_add(backfilled.saturating_mul(page_size));
                entry.cumulative_bytes = entry
                    .cumulative_bytes
                    .saturating_add(frames.saturating_add(backfilled).saturating_mul(page_size));
                entry.db_pages = current.n_page;
            }
            for (relative, name) in [
                ("service_runtime.json", "service_runtime"),
                ("raft/wal/log.json", "raft_log"),
            ] {
                let Ok(metadata) = fs::metadata(data_dir.join(relative)) else {
                    continue;
                };
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                let size = metadata.len();
                if let Some((previous_modified, previous_size)) =
                    previous_files.insert(relative, (modified, size))
                    && previous_modified != modified
                {
                    let entry = pending_files.entry(name.to_owned()).or_default();
                    entry.changes = entry.changes.saturating_add(1);
                    entry.size_bytes = size;
                    entry.growth_bytes = entry
                        .growth_bytes
                        .saturating_add(size.saturating_sub(previous_size));
                }
            }
            if !ticks.is_multiple_of(REPORT_EVERY_TICKS)
                || (pending.is_empty() && pending_files.is_empty())
            {
                continue;
            }
            let stores = pending
                .iter()
                .map(|(store, value)| {
                    (
                        store.clone(),
                        StoreReport {
                            frames_appended: value.frames_appended,
                            bytes_appended: value.bytes_appended,
                            frames_backfilled: value.frames_backfilled,
                            bytes_backfilled: value.bytes_backfilled,
                            cumulative_bytes: value.cumulative_bytes,
                            db_pages: value.db_pages,
                        },
                    )
                })
                .collect();
            let report = WriteReport {
                schema_version: 2,
                generated_at_unix_ms: chrono::Utc::now().timestamp_millis(),
                window_seconds: SAMPLE_INTERVAL.as_secs() * u64::from(REPORT_EVERY_TICKS),
                stores,
                files: std::mem::take(&mut pending_files),
            };
            for (store, value) in &report.stores {
                info!(
                    store,
                    frames_appended = value.frames_appended,
                    bytes_appended = value.bytes_appended,
                    frames_backfilled = value.frames_backfilled,
                    bytes_backfilled = value.bytes_backfilled,
                    "sqlite write diagnostics"
                );
            }
            if let Err(error) = write_report(&data_dir, &report) {
                warn!(%error, "write sqlite write diagnostics");
            }
            pending.clear();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_frames_and_backfill_are_observable() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("probe.sqlite3");
        let shm = directory.path().join("probe.sqlite3-shm");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sample (value INTEGER);")
            .unwrap();
        let baseline = read_wal_index(&shm).expect("WAL index is initialized");

        let tx = connection.unchecked_transaction().unwrap();
        for value in 0..100 {
            tx.execute("INSERT INTO sample (value) VALUES (?1)", [value])
                .unwrap();
        }
        tx.commit().unwrap();
        let after_insert = read_wal_index(&shm).expect("WAL index is readable");
        let (frames, _) = frame_delta(baseline, after_insert);
        assert!(frames > 0, "committed writes append WAL frames");
        let page_count: u32 = connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after_insert.n_page, page_count);
        assert!(after_insert.n_backfill <= after_insert.n_page);
    }

    #[test]
    fn report_round_trips_through_the_diagnostics_file() {
        let directory = tempfile::tempdir().unwrap();
        let mut stores = BTreeMap::new();
        stores.insert(
            "history.sqlite3".to_string(),
            StoreReport {
                frames_appended: 10,
                bytes_appended: 40_960,
                frames_backfilled: 4,
                bytes_backfilled: 16_384,
                cumulative_bytes: 57_344,
                db_pages: 1_024,
            },
        );
        let report = WriteReport {
            schema_version: 2,
            generated_at_unix_ms: 1,
            window_seconds: 30,
            stores,
            files: BTreeMap::new(),
        };
        write_report(directory.path(), &report).unwrap();
        let body = fs::read(directory.path().join(DIAGNOSTICS_FILE)).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert_eq!(
            value["stores"]["history.sqlite3"]["bytes_backfilled"],
            16_384
        );
    }
}
