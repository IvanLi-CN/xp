use super::{
    ConnectionClass, STORE_FILE, StoredMinute, TcpConnectionHistoryError, TcpConnectionHistoryStore,
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const LATEST_CACHE_TTL: Duration = Duration::from_secs(15);

struct CachedMinute {
    at: Instant,
    minute: Option<StoredMinute>,
}

static LATEST_CACHE: LazyLock<Mutex<HashMap<(PathBuf, String), CachedMinute>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl TcpConnectionHistoryStore {
    pub fn open_read_only(data_dir: &Path) -> Result<Self, TcpConnectionHistoryError> {
        let conn = Connection::open_with_flags(
            data_dir.join(STORE_FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(Self { conn })
    }

    pub fn open_existing(data_dir: &Path) -> Result<Self, TcpConnectionHistoryError> {
        let conn = Connection::open(data_dir.join(STORE_FILE))?;
        Ok(Self { conn })
    }

    pub fn latest_minute(
        &self,
        node_id: &str,
    ) -> Result<Option<StoredMinute>, TcpConnectionHistoryError> {
        let current_minute = Utc::now().timestamp().div_euclid(60) * 60;
        let header = self
            .conn
            .query_row(
                "SELECT minute_unix, total, truncated, partial, classes_observed
                 FROM minute_header
                 WHERE node_id = ?1 AND minute_unix < ?2
                 ORDER BY minute_unix DESC
                 LIMIT 1",
                params![node_id, current_minute],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((minute_unix, total, truncated, partial, observed)) = header else {
            return Ok(None);
        };
        let Some(minute) = DateTime::from_timestamp(minute_unix, 0) else {
            return Ok(None);
        };
        let classes_observed = serde_json::from_str::<Vec<String>>(&observed)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|class| ConnectionClass::parse(&class))
            .collect::<Vec<_>>();
        let mut stmt = self.conn.prepare(
            "SELECT class, subject, count
             FROM minute_subject
             WHERE node_id = ?1 AND minute_unix = ?2",
        )?;
        let rows = stmt.query_map(params![node_id, minute_unix], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut counts = BTreeMap::new();
        for row in rows {
            let (class, subject, count) = row?;
            let Some(class) = ConnectionClass::parse(&class) else {
                continue;
            };
            counts.insert((class, subject), count.max(0) as u32);
        }
        Ok(Some(StoredMinute {
            minute,
            total: total.max(0) as u32,
            truncated: truncated != 0,
            partial: partial != 0,
            classes_observed,
            counts,
        }))
    }
}

/// Latest recorded full-minute header for one node, used by the Prometheus exporter.
pub fn local_latest_minute(
    data_dir: &Path,
    node_id: &str,
) -> Result<Option<StoredMinute>, TcpConnectionHistoryError> {
    if !data_dir.join(STORE_FILE).exists() {
        return Ok(None);
    }
    let store = TcpConnectionHistoryStore::open_read_only(data_dir)
        .or_else(|_| TcpConnectionHistoryStore::open_existing(data_dir))?;
    store.latest_minute(node_id)
}

/// Cached latest-minute lookup for scrape handlers; the SQLite read runs off Tokio workers.
pub async fn local_latest_minute_cached(data_dir: &Path, node_id: &str) -> Option<StoredMinute> {
    let key = (data_dir.to_path_buf(), node_id.to_string());
    if let Ok(cache) = LATEST_CACHE.lock()
        && let Some(entry) = cache.get(&key)
        && entry.at.elapsed() < LATEST_CACHE_TTL
    {
        return entry.minute.clone();
    }
    let directory = data_dir.to_path_buf();
    let node = node_id.to_string();
    match tokio::task::spawn_blocking(move || local_latest_minute(&directory, &node)).await {
        Ok(Ok(minute)) => {
            if let Ok(mut cache) = LATEST_CACHE.lock() {
                cache.insert(
                    key,
                    CachedMinute {
                        at: Instant::now(),
                        minute: minute.clone(),
                    },
                );
            }
            minute
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "failed to read latest TCP connection minute");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "latest TCP connection minute task failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cached_latest_minute_does_not_cache_read_errors() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(STORE_FILE), b"not a sqlite database").unwrap();
        let node_id = xp_test_fixtures::primary_node_id();
        assert!(
            local_latest_minute_cached(directory.path(), node_id)
                .await
                .is_none()
        );
        let key = (directory.path().to_path_buf(), node_id.to_string());
        assert!(!LATEST_CACHE.lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn cached_latest_minute_returns_latest_and_reuses_cache_until_ttl() {
        let directory = tempfile::tempdir().unwrap();
        let node_id = xp_test_fixtures::primary_node_id();
        let minute = chrono::DateTime::parse_from_rfc3339(xp_test_fixtures::baseline_timestamp())
            .unwrap()
            .with_timezone(&chrono::Utc);
        let counts = BTreeMap::from([(
            (
                ConnectionClass::Inbound,
                xp_test_fixtures::primary_endpoint_id().to_string(),
            ),
            2,
        )]);
        let mut store = TcpConnectionHistoryStore::open(directory.path()).unwrap();
        store
            .record_minute(
                node_id,
                minute,
                &crate::tcp_connection_history::FullSiteMinuteSample::new(
                    counts,
                    false,
                    false,
                    vec![ConnectionClass::Inbound],
                ),
            )
            .unwrap();
        drop(store);
        let first = local_latest_minute_cached(directory.path(), node_id)
            .await
            .expect("minute header is readable");
        assert_eq!(first.minute, minute);
        assert_eq!(first.total, 2);
        assert_eq!(
            first.counts.get(&(
                ConnectionClass::Inbound,
                xp_test_fixtures::primary_endpoint_id().to_string(),
            )),
            Some(&2)
        );
        std::fs::write(directory.path().join(STORE_FILE), b"not a sqlite database").unwrap();
        let cached = local_latest_minute_cached(directory.path(), node_id)
            .await
            .expect("cached minute survives a broken read within TTL");
        assert_eq!(cached, first);
        let key = (directory.path().to_path_buf(), node_id.to_string());
        if let Ok(mut cache) = LATEST_CACHE.lock()
            && let Some(entry) = cache.get_mut(&key)
        {
            entry.at = Instant::now() - LATEST_CACHE_TTL - Duration::from_secs(1);
        }
        assert!(
            local_latest_minute_cached(directory.path(), node_id)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn latest_minute_ignores_the_open_current_minute() {
        let directory = tempfile::tempdir().unwrap();
        let node_id = xp_test_fixtures::primary_node_id();
        let current_minute = Utc::now().timestamp().div_euclid(60) * 60;
        let closed_minute = current_minute - 60;
        let mut store = TcpConnectionHistoryStore::open(directory.path()).unwrap();
        for minute in [closed_minute, current_minute] {
            store
                .record_minute(
                    node_id,
                    DateTime::from_timestamp(minute, 0).unwrap(),
                    &crate::tcp_connection_history::FullSiteMinuteSample::new(
                        BTreeMap::new(),
                        false,
                        false,
                        Vec::new(),
                    ),
                )
                .unwrap();
        }
        let latest = local_latest_minute(directory.path(), node_id)
            .unwrap()
            .expect("closed minute");
        assert_eq!(latest.minute.timestamp(), closed_minute);
    }
}
