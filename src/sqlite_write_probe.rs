use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::time::MissedTickBehavior;
use tracing::info;

/// WAL-index header version stored by SQLite in the `-shm` file.
const WAL_INDEX_VERSION: u32 = 3_007_000;
const WAL_INDEX_HEADER_BYTES: usize = 48;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug)]
struct WalIndex {
    salt: [u32; 2],
    mx_frame: u32,
    n_backfill: u32,
    page_size: u32,
}

/// Reads the committed-frame counters SQLite keeps in the WAL-index header. This is read-only:
/// it never opens the database or takes a SQLite lock.
fn read_wal_index(shm: &Path) -> Option<WalIndex> {
    let mut file = File::open(shm).ok()?;
    let mut header = [0u8; WAL_INDEX_HEADER_BYTES * 2];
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
            n_backfill: u32::from_ne_bytes(head[20..24].try_into().ok()?),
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

/// Emits per-store WAL append and checkpoint-backfill bytes once per minute. Gated by
/// `XP_SQLITE_WRITE_DIAGNOSTICS` so normal deployments keep the previous log volume.
pub(crate) fn spawn(data_dir: PathBuf) {
    if std::env::var_os("XP_SQLITE_WRITE_DIAGNOSTICS").is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut previous: HashMap<PathBuf, WalIndex> = HashMap::new();
        let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let Ok(entries) = std::fs::read_dir(&data_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(store) = name.strip_suffix("-shm") else {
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
                info!(
                    store = %store,
                    frames_appended = frames,
                    bytes_appended = frames.saturating_mul(page_size),
                    frames_backfilled = backfilled,
                    bytes_backfilled = backfilled.saturating_mul(page_size),
                    "sqlite write diagnostics"
                );
            }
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

        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let after_checkpoint = read_wal_index(&shm).expect("WAL index is readable");
        let (_, backfilled) = frame_delta(after_insert, after_checkpoint);
        assert!(
            backfilled > 0 || after_checkpoint.mx_frame == 0,
            "checkpoint backfills or resets frames"
        );
    }
}
