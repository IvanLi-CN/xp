use std::sync::Arc;

use rusqlite::params;

use crate::sqlite_maintenance::{
    DRAIN_VACUUM_PAGES, INCREMENTAL_VACUUM_PAGES, maintain_local_sqlite,
};

use super::UptimeHandle;

pub(crate) const LOCAL_UPTIME_RETENTION_SECONDS: u64 = 24 * 60 * 60;
pub(super) const PRUNE_BATCH_LIMIT: usize = 1_000;
pub(super) const MAINTENANCE_INITIAL_DELAY_SECS: u64 = 5;
pub(super) const MAINTENANCE_DRAIN_INTERVAL_SECS: u64 = 5;
pub(super) const MAINTENANCE_IDLE_INTERVAL_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct MaintenanceOutcome {
    pub(super) deleted_observations: usize,
    pub(super) deleted_capture_gaps: usize,
    pub(super) deleted_runs: usize,
    pub(super) has_more_rows: bool,
    pub(super) has_more_free_pages: bool,
    pub(super) converted_auto_vacuum: bool,
}

impl MaintenanceOutcome {
    pub(super) fn needs_drain(self) -> bool {
        self.has_more_rows || self.has_more_free_pages
    }
}

impl UptimeHandle {
    pub(super) async fn maintain_retention(
        &self,
        now_unix_seconds: u64,
        retention_seconds: u64,
    ) -> Result<MaintenanceOutcome, rusqlite::Error> {
        self.maintain_retention_with_limit(now_unix_seconds, retention_seconds, PRUNE_BATCH_LIMIT)
            .await
    }

    async fn maintain_retention_with_limit(
        &self,
        now_unix_seconds: u64,
        retention_seconds: u64,
        batch_limit: usize,
    ) -> Result<MaintenanceOutcome, rusqlite::Error> {
        let cutoff =
            i64::try_from(now_unix_seconds.saturating_sub(retention_seconds)).unwrap_or(i64::MAX);
        let limit = i64::try_from(batch_limit.max(1)).unwrap_or(i64::MAX);
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let mut runtime = inner.blocking_lock();
            let tx = runtime.connection.transaction()?;
            let deleted_observations = tx.execute(
                "DELETE FROM uptime_observations
                 WHERE id IN (
                     SELECT id FROM uptime_observations
                     WHERE enqueued = 1 AND observed_at_unix_seconds < ?1
                     ORDER BY observed_at_unix_seconds, id
                     LIMIT ?2
                 )",
                params![cutoff, limit],
            )?;
            let deleted_capture_gaps = tx.execute(
                "DELETE FROM uptime_capture_gaps
                 WHERE id IN (
                     SELECT id FROM uptime_capture_gaps
                     WHERE enqueued = 1 AND end_slot_unix_seconds < ?1
                     ORDER BY end_slot_unix_seconds, id
                     LIMIT ?2
                 )",
                params![cutoff, limit],
            )?;
            let deleted_runs = tx.execute(
                "DELETE FROM uptime_runs
                 WHERE run_id IN (
                     SELECT run_id FROM uptime_runs
                     WHERE created_at_unix_seconds < ?1
                     ORDER BY created_at_unix_seconds, run_id
                     LIMIT ?2
                 )",
                params![cutoff, limit],
            )?;
            let has_more_drafts = super::draft::cleanup_expired_draft_tests_with_limit(
                &tx,
                now_unix_seconds,
                batch_limit,
            )?;
            tx.commit()?;

            let has_more_rows = deleted_observations >= batch_limit.max(1)
                || deleted_capture_gaps >= batch_limit.max(1)
                || deleted_runs >= batch_limit.max(1)
                || has_more_drafts;
            let vacuum_pages = if has_more_rows {
                DRAIN_VACUUM_PAGES
            } else {
                INCREMENTAL_VACUUM_PAGES
            };
            let step = maintain_local_sqlite(
                &runtime.connection,
                &runtime.data_dir,
                vacuum_pages,
                !has_more_rows,
            );
            Ok(MaintenanceOutcome {
                deleted_observations,
                deleted_capture_gaps,
                deleted_runs,
                has_more_rows,
                has_more_free_pages: step.has_more_free_pages,
                converted_auto_vacuum: step.converted_auto_vacuum,
            })
        })
        .await
        .map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ABORT),
                Some(format!("uptime maintenance task failed: {error}")),
            )
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        sqlite_maintenance::RETAINED_JOURNAL_BYTES,
        uptime_monitor::{Observation, ObservationError, ObservationOutcome},
        uptime_runtime::{AdHocRun, AdHocRunState},
    };
    use rusqlite::Connection;

    const AUTO_VACUUM_INCREMENTAL: i64 = 2;

    fn obs(monitor_id: &str, ts: u64) -> Observation {
        Observation {
            monitor_id: monitor_id.to_owned(),
            revision: 1,
            observer_node_id: "node-1".to_owned(),
            expected_observer_count: 1,
            observer_set_node_ids: vec!["node-1".to_owned()],
            slot_unix_seconds: ts,
            observed_at_unix_seconds: ts,
            outcome: ObservationOutcome::Success,
            error: None,
            latency_ms: Some(xp_test_fixtures::number_value4()),
            status_code: Some(200),
            packet_loss_percent: 0,
            ad_hoc: false,
        }
    }

    #[tokio::test]
    async fn maintenance_prunes_only_enqueued_and_expired_rows() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let old = now - LOCAL_UPTIME_RETENTION_SECONDS - 60;
        let recent = now - 60;

        handle
            .record_with_id("old-enqueued".into(), obs("m1", old))
            .await
            .unwrap();
        handle
            .record_with_id("old-pending".into(), obs("m1", old + 1))
            .await
            .unwrap();
        handle
            .record_with_id("new-enqueued".into(), obs("m1", recent))
            .await
            .unwrap();
        handle
            .mark_enqueued(&["old-enqueued".into(), "new-enqueued".into()])
            .await
            .unwrap();

        handle
            .create_ad_hoc_run(&AdHocRun {
                run_id: xp_test_fixtures::primary_probe_run_id().to_owned(),
                monitor_id: "m1".into(),
                state: AdHocRunState::Succeeded,
                created_at_unix_seconds: old,
                completed_at_unix_seconds: Some(old),
                observation: None,
                reason: None,
            })
            .await
            .unwrap();
        handle
            .create_ad_hoc_run(&AdHocRun {
                run_id: xp_test_fixtures::secondary_probe_run_id().to_owned(),
                monitor_id: "m1".into(),
                state: AdHocRunState::Succeeded,
                created_at_unix_seconds: recent,
                completed_at_unix_seconds: Some(recent),
                observation: None,
                reason: None,
            })
            .await
            .unwrap();

        {
            let runtime = handle.inner.lock().await;
            for (id, end_slot, enqueued) in [
                ("gap-old-done", old, 1),
                ("gap-old-pending", old, 0),
                ("gap-old-claimed", old, 2),
                ("gap-new-done", recent, 1),
            ] {
                runtime
                    .connection
                    .execute(
                        "INSERT INTO uptime_capture_gaps
                         (id, monitor_id, revision, observer_node_id, interval_seconds,
                          observer_set_node_ids_json, start_slot_unix_seconds,
                          end_slot_unix_seconds, enqueued)
                         VALUES (?1, 'm1', 1, 'node-1', 60, '[]', ?2, ?2, ?3)",
                        params![id, end_slot as i64, enqueued],
                    )
                    .unwrap();
            }
            for (run_id, expires_at, state) in [
                ("expired-interrupted", now - 900, "interrupted"),
                ("expired-succeeded", now - 900, "succeeded"),
                ("recent-interrupted", now - 899, "interrupted"),
                ("recent-succeeded", now - 899, "succeeded"),
                ("active-running", now + 300, "running"),
            ] {
                runtime
                    .connection
                    .execute(
                        "INSERT INTO uptime_draft_tests
                             (run_id, expires_at_unix_seconds, state, payload)
                         VALUES (?1, ?2, ?3, X'7B7D')",
                        params![run_id, expires_at as i64, state],
                    )
                    .unwrap();
            }
            for (key_hash, expires_at) in [("expired-key", now), ("active-key", now + 300)] {
                runtime
                    .connection
                    .execute(
                        "INSERT INTO uptime_draft_test_idempotency
                             (caller_fingerprint, key_hash, snapshot_hash, run_id,
                              expires_at_unix_seconds)
                         VALUES ('caller', ?1, 'snap', 'r1', ?2)",
                        params![key_hash, expires_at as i64],
                    )
                    .unwrap();
            }
        }

        let outcome = handle
            .maintain_retention(now, LOCAL_UPTIME_RETENTION_SECONDS)
            .await
            .unwrap();
        assert_eq!(outcome.deleted_observations, 1);
        assert_eq!(outcome.deleted_capture_gaps, 1);
        assert_eq!(outcome.deleted_runs, 1);
        assert!(!outcome.has_more_rows);

        let runtime = handle.inner.lock().await;
        let obs_ids: Vec<String> = runtime
            .connection
            .prepare("SELECT id FROM uptime_observations ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(obs_ids, vec!["new-enqueued", "old-pending"]);

        let gap_ids: Vec<String> = runtime
            .connection
            .prepare("SELECT id FROM uptime_capture_gaps ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            gap_ids,
            vec!["gap-new-done", "gap-old-claimed", "gap-old-pending"]
        );

        let run_ids: Vec<String> = runtime
            .connection
            .prepare("SELECT run_id FROM uptime_runs ORDER BY run_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(run_ids, vec![xp_test_fixtures::secondary_probe_run_id()]);

        let draft_ids: Vec<String> = runtime
            .connection
            .prepare("SELECT run_id FROM uptime_draft_tests ORDER BY run_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            draft_ids,
            vec!["active-running", "recent-interrupted", "recent-succeeded"]
        );

        let idempotency_keys: Vec<String> = runtime
            .connection
            .prepare("SELECT key_hash FROM uptime_draft_test_idempotency ORDER BY key_hash")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(idempotency_keys, vec!["active-key"]);
    }

    #[tokio::test]
    async fn maintenance_reports_more_free_pages_and_drains_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let old = now - LOCAL_UPTIME_RETENTION_SECONDS - 600;
        let padding = "x".repeat(2048);
        for i in 0..200 {
            let id = format!("big-{i:03}");
            let mut item = obs("m1", old + i);
            item.outcome = ObservationOutcome::Failure;
            item.error = Some(ObservationError::TotalTimeout);
            item.monitor_id = format!("m-{padding}");
            handle.record_with_id(id.clone(), item).await.unwrap();
            handle.mark_enqueued(&[id]).await.unwrap();
        }
        let first = handle
            .maintain_retention(now, LOCAL_UPTIME_RETENTION_SECONDS)
            .await
            .unwrap();
        assert_eq!(first.deleted_observations, 200);
        assert!(first.has_more_free_pages);
        assert!(first.needs_drain());

        let mut remaining_more = first.has_more_free_pages;
        for _ in 0..20 {
            if !remaining_more {
                break;
            }
            let next = handle
                .maintain_retention(now, LOCAL_UPTIME_RETENTION_SECONDS)
                .await
                .unwrap();
            remaining_more = next.has_more_free_pages;
        }
        assert!(!remaining_more);
        let runtime = handle.inner.lock().await;
        let freelist: i64 = runtime
            .connection
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(freelist, 0);
    }

    #[tokio::test]
    async fn maintenance_respects_batch_limit_and_converts_legacy_after_drain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uptime.sqlite3");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE uptime_observations (
                id TEXT PRIMARY KEY,
                monitor_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                observer_node_id TEXT NOT NULL,
                slot_unix_seconds INTEGER NOT NULL,
                observed_at_unix_seconds INTEGER NOT NULL,
                ad_hoc INTEGER NOT NULL,
                enqueued INTEGER NOT NULL DEFAULT 0,
                payload BLOB NOT NULL
            );",
        )
        .unwrap();
        drop(conn);

        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let old = now - LOCAL_UPTIME_RETENTION_SECONDS - 600;
        for i in 0..3 {
            let id = format!("obs-{i}");
            handle
                .record_with_id(id.clone(), obs("m1", old + i * 60))
                .await
                .unwrap();
            handle.mark_enqueued(&[id]).await.unwrap();
        }
        {
            let runtime = handle.inner.lock().await;
            for i in 0..4 {
                runtime
                    .connection
                    .execute(
                        "INSERT INTO uptime_draft_tests
                             (run_id, expires_at_unix_seconds, state, payload)
                         VALUES (?1, ?2, 'succeeded', X'7B7D')",
                        params![format!("draft-{i}"), (now - 1_000) as i64],
                    )
                    .unwrap();
            }
        }

        let first = handle
            .maintain_retention_with_limit(now, LOCAL_UPTIME_RETENTION_SECONDS, 2)
            .await
            .unwrap();
        assert_eq!(first.deleted_observations, 2);
        assert!(first.has_more_rows);
        assert!(!first.converted_auto_vacuum);
        assert!(first.needs_drain());

        let second = handle
            .maintain_retention_with_limit(now, LOCAL_UPTIME_RETENTION_SECONDS, 2)
            .await
            .unwrap();
        assert_eq!(second.deleted_observations, 1);
        assert!(second.has_more_rows);
        assert!(!second.converted_auto_vacuum);

        let third = handle
            .maintain_retention_with_limit(now, LOCAL_UPTIME_RETENTION_SECONDS, 2)
            .await
            .unwrap();
        assert_eq!(third.deleted_observations, 0);
        assert!(!third.has_more_rows);
        assert!(third.converted_auto_vacuum);

        let runtime = handle.inner.lock().await;
        let mode: i64 = runtime
            .connection
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, AUTO_VACUUM_INCREMENTAL);
    }

    #[tokio::test]
    async fn fresh_uptime_store_uses_incremental_vacuum_and_journal_limit() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let runtime = handle.inner.lock().await;
        let mode: i64 = runtime
            .connection
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        let limit: i64 = runtime
            .connection
            .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, AUTO_VACUUM_INCREMENTAL);
        assert_eq!(limit, RETAINED_JOURNAL_BYTES);
    }
}
