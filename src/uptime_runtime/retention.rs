use std::sync::Arc;

use rusqlite::params;

use crate::sqlite_maintenance::{
    DRAIN_VACUUM_PAGES, INCREMENTAL_VACUUM_PAGES, maintain_local_sqlite,
};

use super::UptimeHandle;

pub(super) const LOCAL_UPTIME_RETENTION_SECONDS: u64 = 6 * 60 * 60;
pub(super) const PRUNE_BATCH_LIMIT: usize = 1_000;
pub(super) const MAINTENANCE_INITIAL_DELAY_SECS: u64 = 5;
pub(super) const MAINTENANCE_DRAIN_INTERVAL_SECS: u64 = 5;
pub(super) const MAINTENANCE_IDLE_INTERVAL_SECS: u64 = 60;

impl UptimeHandle {
    pub(super) async fn maintain_retention(
        &self,
        now_unix_seconds: u64,
        draining: bool,
    ) -> Result<bool, rusqlite::Error> {
        self.maintain_retention_with_limit(now_unix_seconds, PRUNE_BATCH_LIMIT, draining)
            .await
    }

    async fn maintain_retention_with_limit(
        &self,
        now_unix_seconds: u64,
        batch_limit: usize,
        draining: bool,
    ) -> Result<bool, rusqlite::Error> {
        let cutoff = i64::try_from(now_unix_seconds.saturating_sub(LOCAL_UPTIME_RETENTION_SECONDS))
            .unwrap_or(i64::MAX);
        let cap = batch_limit.max(1);
        let limit = i64::try_from(cap).unwrap_or(i64::MAX);
        let mut runtime = Arc::clone(&self.inner).lock_owned().await;
        tokio::task::spawn_blocking(move || {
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

            let has_more_rows = deleted_observations >= cap
                || deleted_capture_gaps >= cap
                || deleted_runs >= cap
                || has_more_drafts;
            let vacuum_pages = if has_more_rows || draining {
                DRAIN_VACUUM_PAGES
            } else {
                INCREMENTAL_VACUUM_PAGES
            };
            let has_more_free_pages = maintain_local_sqlite(
                &runtime.connection,
                &runtime.data_dir,
                vacuum_pages,
                !has_more_rows,
            );
            Ok(has_more_rows || has_more_free_pages)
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

        assert!(!handle.maintain_retention(now, false).await.unwrap());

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
        let mut needs_drain = handle.maintain_retention(now, false).await.unwrap();
        assert!(needs_drain);
        {
            let runtime = handle.inner.lock().await;
            let obs_count: i64 = runtime
                .connection
                .query_row("SELECT COUNT(*) FROM uptime_observations", [], |r| r.get(0))
                .unwrap();
            assert_eq!(obs_count, 0);
        }

        for _ in 0..20 {
            if !needs_drain {
                break;
            }
            needs_drain = handle.maintain_retention(now, true).await.unwrap();
        }
        assert!(!needs_drain);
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

        assert!(
            handle
                .maintain_retention_with_limit(now, 2, false)
                .await
                .unwrap()
        );
        {
            let runtime = handle.inner.lock().await;
            let count: i64 = runtime
                .connection
                .query_row("SELECT COUNT(*) FROM uptime_observations", [], |r| r.get(0))
                .unwrap();
            let draft_count: i64 = runtime
                .connection
                .query_row("SELECT COUNT(*) FROM uptime_draft_tests", [], |r| r.get(0))
                .unwrap();
            let mode: i64 = runtime
                .connection
                .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
            assert_eq!(draft_count, 2);
            assert_eq!(mode, 0);
        }

        assert!(
            handle
                .maintain_retention_with_limit(now, 2, true)
                .await
                .unwrap()
        );
        {
            let runtime = handle.inner.lock().await;
            let obs_count: i64 = runtime
                .connection
                .query_row("SELECT COUNT(*) FROM uptime_observations", [], |r| r.get(0))
                .unwrap();
            let draft_count: i64 = runtime
                .connection
                .query_row("SELECT COUNT(*) FROM uptime_draft_tests", [], |r| r.get(0))
                .unwrap();
            let mode: i64 = runtime
                .connection
                .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
                .unwrap();
            assert_eq!(obs_count, 0);
            assert_eq!(draft_count, 0);
            assert_eq!(mode, 0);
        }

        assert!(
            !handle
                .maintain_retention_with_limit(now, 2, true)
                .await
                .unwrap()
        );
        let runtime = handle.inner.lock().await;
        let draft_count: i64 = runtime
            .connection
            .query_row("SELECT COUNT(*) FROM uptime_draft_tests", [], |r| r.get(0))
            .unwrap();
        let mode: i64 = runtime
            .connection
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(draft_count, 0);
        assert_eq!(mode, AUTO_VACUUM_INCREMENTAL);
    }

    #[tokio::test]
    async fn maintenance_reclaims_drain_vacuum_pages_when_rows_or_draining() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let old = now - LOCAL_UPTIME_RETENTION_SECONDS - 600;
        for i in 0..3 {
            let id = format!("row-{i}");
            handle
                .record_with_id(id.clone(), obs("m1", old + i * 60))
                .await
                .unwrap();
            handle.mark_enqueued(&[id]).await.unwrap();
        }
        let before: u32 = {
            let runtime = handle.inner.lock().await;
            runtime
                .connection
                .execute_batch(
                    "BEGIN;
                     CREATE TABLE scratch(payload BLOB NOT NULL);
                     INSERT INTO scratch VALUES(zeroblob(6291456));
                     DROP TABLE scratch;
                     COMMIT;",
                )
                .unwrap();
            runtime
                .connection
                .query_row("PRAGMA freelist_count", [], |r| r.get(0))
                .unwrap()
        };
        assert!(before > DRAIN_VACUUM_PAGES * 2);

        // `has_more_rows == true` with `draining == false` still uses DRAIN_VACUUM_PAGES (512).
        assert!(
            handle
                .maintain_retention_with_limit(now, 2, false)
                .await
                .unwrap()
        );
        let after_rows: u32 = handle
            .inner
            .lock()
            .await
            .connection
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before.saturating_sub(after_rows), DRAIN_VACUUM_PAGES);

        // Subsequent `draining == true` tick with no more rows still drains 512 pages.
        assert!(
            handle
                .maintain_retention_with_limit(now, 2, true)
                .await
                .unwrap()
        );
        let after_drain: u32 = handle
            .inner
            .lock()
            .await
            .connection
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after_rows.saturating_sub(after_drain), DRAIN_VACUUM_PAGES);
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
        assert_eq!(limit, 1024 * 1024);
    }

    #[tokio::test]
    async fn journal_capture_pause_suspends_capture_and_rejects_only_ad_hoc_writes() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let monitor = crate::uptime_monitor::ServiceMonitor {
            monitor_id: "m1".to_owned(),
            name: "Example".to_owned(),
            target: crate::uptime_monitor::MonitorTarget::Tcping {
                host: xp_test_fixtures::primary_host().to_owned(),
                port: 443,
            },
            interval_seconds: 60,
            observer_policy: crate::uptime_monitor::ObserverPolicy {
                mode: crate::uptime_monitor::ObserverPolicyMode::Include,
                node_ids: vec!["node-1".to_owned()],
            },
            lifecycle: crate::uptime_monitor::MonitorLifecycle::Active,
            revision: 1,
            revision_effective_at_unix_seconds: 60,
        };

        handle.set_journal_capture_paused(true);
        assert!(handle.capture_state().await.unwrap().suspended);

        let mut ad_hoc = obs("m1", 120);
        ad_hoc.ad_hoc = true;
        assert!(
            !handle
                .record_with_id("adhoc-1".into(), ad_hoc)
                .await
                .unwrap()
        );
        assert!(
            handle
                .record_with_id("sched-1".into(), obs("m1", 120))
                .await
                .unwrap()
        );
        let stored_ids: Vec<String> = handle
            .inner
            .lock()
            .await
            .connection
            .prepare("SELECT id FROM uptime_observations ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(stored_ids, vec!["sched-1"]);
        assert!(
            handle
                .record_capture_gap(&monitor, "node-1".into(), vec!["node-1".into()], 180)
                .await
                .unwrap()
        );
        assert!(
            handle
                .record_capture_gap(&monitor, "node-1".into(), vec!["node-1".into()], 240)
                .await
                .unwrap()
        );
        let gaps = handle.capture_gaps("m1", 0, 300, 10).await.unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].range.start_slot_unix_seconds, 180);
        assert_eq!(gaps[0].range.end_slot_unix_seconds, 240);

        handle.set_journal_capture_paused(false);
        assert!(!handle.capture_state().await.unwrap().suspended);
        let mut ad_hoc_after = obs("m1", 300);
        ad_hoc_after.ad_hoc = true;
        assert!(
            handle
                .record_with_id("adhoc-2".into(), ad_hoc_after)
                .await
                .unwrap()
        );

        // Enforce the 6-hour absolute retention boundary (cutoff = now - 6 * 3600).
        let now = 100_000_u64;
        let six_hours = 6 * 60 * 60;
        handle
            .record_with_id("expired-6h".into(), obs("m1", now - six_hours - 1))
            .await
            .unwrap();
        handle
            .record_with_id("boundary-6h".into(), obs("m1", now - six_hours))
            .await
            .unwrap();
        handle
            .mark_enqueued(&["expired-6h".into(), "boundary-6h".into()])
            .await
            .unwrap();
        let _ = handle.maintain_retention(now, false).await.unwrap();
        let kept_ids: Vec<String> = handle
            .inner
            .lock()
            .await
            .connection
            .prepare("SELECT id FROM uptime_observations ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kept_ids, vec!["adhoc-2", "boundary-6h", "sched-1"]);
    }
}
