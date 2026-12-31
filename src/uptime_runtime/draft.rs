use rusqlite::{Connection, OptionalExtension, params};

use super::UptimeHandle;

pub const DRAFT_TEST_TTL_SECONDS: u64 = 15 * 60;
const DRAFT_TEST_TOMBSTONE_TTL_SECONDS: u64 = 15 * 60;
const MAX_DRAFT_TEST_TOMBSTONES: i64 = 10_000;

pub(super) fn initialize_idempotency_tables(
    connection: &Connection,
) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS uptime_draft_test_idempotency (
            caller_fingerprint TEXT NOT NULL,
            key_hash TEXT NOT NULL,
            snapshot_hash TEXT NOT NULL,
            run_id TEXT NOT NULL,
            expires_at_unix_seconds INTEGER NOT NULL,
            PRIMARY KEY (caller_fingerprint, key_hash)
        );
        CREATE INDEX IF NOT EXISTS uptime_draft_test_idempotency_expiry
            ON uptime_draft_test_idempotency (expires_at_unix_seconds);
        CREATE INDEX IF NOT EXISTS uptime_draft_test_idempotency_run_id
            ON uptime_draft_test_idempotency (run_id);",
    )
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftClusterTestState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Unsupported,
    Interrupted,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DraftClusterTestObserver {
    pub node_id: String,
    pub state: DraftClusterTestState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_unix_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at_unix_seconds: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DraftClusterTestObserverUpdate {
    pub node_id: String,
    pub state: DraftClusterTestState,
    pub latency_ms: Option<u32>,
    pub status_code: Option<u16>,
    pub error: Option<String>,
    pub observed_at_unix_seconds: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DraftClusterTest {
    pub run_id: String,
    pub target: crate::uptime_monitor::MonitorTarget,
    pub observer_policy: crate::uptime_monitor::ObserverPolicy,
    pub observer_node_ids: Vec<String>,
    pub coordinator_node_id: String,
    pub state: DraftClusterTestState,
    pub created_at_unix_seconds: u64,
    pub expires_at_unix_seconds: u64,
    pub observers: Vec<DraftClusterTestObserver>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub enum DraftTestCreateOutcome {
    Created(DraftClusterTest),
    Existing(DraftClusterTest),
    IdempotencyConflict,
}

impl UptimeHandle {
    pub async fn create_draft_test(&self, run: &DraftClusterTest) -> Result<(), rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let payload = serde_json::to_vec(run)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        runtime.connection.execute(
            "INSERT INTO uptime_draft_tests (run_id, expires_at_unix_seconds, state, payload)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                run.run_id,
                i64::try_from(run.expires_at_unix_seconds).unwrap_or(i64::MAX),
                draft_test_state_name(&run.state),
                payload,
            ],
        )?;
        Ok(())
    }

    pub async fn create_draft_test_idempotent(
        &self,
        run: &DraftClusterTest,
        caller_fingerprint: &str,
        idempotency_key_hash: Option<&str>,
        snapshot_hash: &str,
        now: u64,
    ) -> Result<DraftTestCreateOutcome, rusqlite::Error> {
        let mut runtime = std::sync::Arc::clone(&self.inner).lock_owned().await;
        let run = run.clone();
        let caller_fingerprint = caller_fingerprint.to_owned();
        let idempotency_key_hash = idempotency_key_hash.map(str::to_owned);
        let snapshot_hash = snapshot_hash.to_owned();
        tokio::task::spawn_blocking(move || {
            cleanup_expired_draft_tests_with_limit(
                &runtime.connection,
                now,
                super::retention::PRUNE_BATCH_LIMIT,
            )?;
            let Some(idempotency_key_hash) = idempotency_key_hash else {
                let payload = serde_json::to_vec(&run)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                runtime.connection.execute(
                    "INSERT INTO uptime_draft_tests
                         (run_id, expires_at_unix_seconds, state, payload)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        run.run_id,
                        i64::try_from(run.expires_at_unix_seconds).unwrap_or(i64::MAX),
                        draft_test_state_name(&run.state),
                        payload,
                    ],
                )?;
                return Ok(DraftTestCreateOutcome::Created(run));
            };

            let transaction = runtime.connection.transaction()?;
            let existing: Option<(String, String)> = transaction
                .query_row(
                    "SELECT run_id, snapshot_hash
                     FROM uptime_draft_test_idempotency
                     WHERE caller_fingerprint = ?1 AND key_hash = ?2
                       AND expires_at_unix_seconds > ?3",
                    params![
                        caller_fingerprint,
                        idempotency_key_hash,
                        i64::try_from(now).unwrap_or(i64::MAX),
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((existing_run_id, existing_snapshot_hash)) = existing {
                if existing_snapshot_hash != snapshot_hash {
                    transaction.rollback()?;
                    return Ok(DraftTestCreateOutcome::IdempotencyConflict);
                }
                let payload: Option<Vec<u8>> = transaction
                    .query_row(
                        "SELECT payload FROM uptime_draft_tests WHERE run_id = ?1",
                        [existing_run_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(payload) = payload {
                    let existing_run = serde_json::from_slice(&payload).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Blob,
                            Box::new(error),
                        )
                    })?;
                    transaction.rollback()?;
                    return Ok(DraftTestCreateOutcome::Existing(existing_run));
                }
            }

            let payload = serde_json::to_vec(&run)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            transaction.execute(
                "INSERT INTO uptime_draft_tests
                     (run_id, expires_at_unix_seconds, state, payload)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    run.run_id,
                    i64::try_from(run.expires_at_unix_seconds).unwrap_or(i64::MAX),
                    draft_test_state_name(&run.state),
                    payload,
                ],
            )?;
            transaction.execute(
                "INSERT OR REPLACE INTO uptime_draft_test_idempotency
                 (caller_fingerprint, key_hash, snapshot_hash, run_id, expires_at_unix_seconds)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    caller_fingerprint,
                    idempotency_key_hash,
                    snapshot_hash,
                    run.run_id,
                    i64::try_from(run.expires_at_unix_seconds).unwrap_or(i64::MAX),
                ],
            )?;
            transaction.commit()?;
            Ok(DraftTestCreateOutcome::Created(run))
        })
        .await
        .map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ABORT),
                Some(format!("draft test task failed: {error}")),
            )
        })?
    }

    pub async fn draft_test(
        &self,
        run_id: &str,
        now: u64,
    ) -> Result<Option<DraftClusterTest>, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let payload: Option<Vec<u8>> = runtime
            .connection
            .query_row(
                "SELECT payload FROM uptime_draft_tests WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let mut run: DraftClusterTest = serde_json::from_slice(&payload).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Blob,
                Box::new(error),
            )
        })?;
        if now >= run.expires_at_unix_seconds {
            run.state = DraftClusterTestState::Interrupted;
            run.observers.clear();
            run.reason = Some("expired".to_owned());
            let payload = serde_json::to_vec(&run)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            runtime.connection.execute(
                "UPDATE uptime_draft_tests
                 SET state = 'interrupted', payload = ?2
                 WHERE run_id = ?1",
                params![run_id, payload],
            )?;
        }
        Ok(Some(run))
    }

    pub async fn update_draft_test_observer(
        &self,
        run_id: &str,
        update: DraftClusterTestObserverUpdate,
    ) -> Result<(), rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let payload: Vec<u8> = runtime.connection.query_row(
            "SELECT payload FROM uptime_draft_tests WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )?;
        let mut run: DraftClusterTest = serde_json::from_slice(&payload).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Blob,
                Box::new(error),
            )
        })?;
        if matches!(run.state, DraftClusterTestState::Interrupted) {
            return Ok(());
        }
        if let Some(observer) = run
            .observers
            .iter_mut()
            .find(|observer| observer.node_id == update.node_id)
        {
            observer.state = update.state;
            observer.latency_ms = update.latency_ms;
            observer.status_code = update.status_code;
            observer.error = update.error;
            if observer.started_at_unix_seconds.is_none() {
                observer.started_at_unix_seconds = Some(update.observed_at_unix_seconds);
            }
            observer.completed_at_unix_seconds = Some(update.observed_at_unix_seconds);
        }
        if run.observers.iter().any(|observer| {
            matches!(
                observer.state,
                DraftClusterTestState::Running | DraftClusterTestState::Queued
            )
        }) {
            run.state = DraftClusterTestState::Running;
        } else if run
            .observers
            .iter()
            .any(|observer| matches!(observer.state, DraftClusterTestState::Failed))
        {
            run.state = DraftClusterTestState::Failed;
        } else if run
            .observers
            .iter()
            .all(|observer| matches!(observer.state, DraftClusterTestState::Unsupported))
        {
            run.state = DraftClusterTestState::Unsupported;
        } else {
            run.state = DraftClusterTestState::Succeeded;
        }
        let payload = serde_json::to_vec(&run)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        runtime.connection.execute(
            "UPDATE uptime_draft_tests SET state = ?2, payload = ?3 WHERE run_id = ?1",
            params![run_id, draft_test_state_name(&run.state), payload],
        )?;
        Ok(())
    }

    pub async fn interrupt_draft_test(
        &self,
        run_id: &str,
        reason: &str,
    ) -> Result<(), rusqlite::Error> {
        let runtime = self.inner.lock().await;
        let payload: Vec<u8> = runtime.connection.query_row(
            "SELECT payload FROM uptime_draft_tests WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )?;
        let mut run: DraftClusterTest = serde_json::from_slice(&payload).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Blob,
                Box::new(error),
            )
        })?;
        run.state = DraftClusterTestState::Interrupted;
        run.observers.clear();
        run.reason = Some(reason.to_owned());
        let payload = serde_json::to_vec(&run)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        runtime.connection.execute(
            "UPDATE uptime_draft_tests SET state = 'interrupted', payload = ?2 WHERE run_id = ?1",
            params![run_id, payload],
        )?;
        Ok(())
    }
}

pub(super) fn cleanup_expired_draft_tests_with_limit(
    connection: &Connection,
    now_unix_seconds: u64,
    batch_limit: usize,
) -> Result<bool, rusqlite::Error> {
    cleanup_expired_draft_tests_with_limits(
        connection,
        now_unix_seconds,
        batch_limit,
        MAX_DRAFT_TEST_TOMBSTONES,
    )
}

fn cleanup_expired_draft_tests_with_limits(
    connection: &Connection,
    now_unix_seconds: u64,
    batch_limit: usize,
    max_tombstones: i64,
) -> Result<bool, rusqlite::Error> {
    let cap = batch_limit.max(1);
    let limit = i64::try_from(cap).unwrap_or(i64::MAX);
    let tombstone_cutoff = now_unix_seconds.saturating_sub(DRAFT_TEST_TOMBSTONE_TTL_SECONDS);
    let deleted_idempotency = connection.execute(
        "DELETE FROM uptime_draft_test_idempotency
         WHERE rowid IN (
             SELECT rowid FROM uptime_draft_test_idempotency
             WHERE expires_at_unix_seconds <= ?1
             ORDER BY expires_at_unix_seconds, rowid
             LIMIT ?2
         )",
        params![i64::try_from(now_unix_seconds).unwrap_or(i64::MAX), limit],
    )?;
    let deleted_drafts = connection.execute(
        "DELETE FROM uptime_draft_tests
         WHERE run_id IN (
             SELECT run_id FROM uptime_draft_tests
             WHERE expires_at_unix_seconds <= ?1
             ORDER BY expires_at_unix_seconds, run_id
             LIMIT ?2
         )",
        params![i64::try_from(tombstone_cutoff).unwrap_or(i64::MAX), limit],
    )?;
    let remaining_draft_budget = cap.saturating_sub(deleted_drafts);
    let deleted_overflow = if remaining_draft_budget == 0 {
        0
    } else {
        let overflow_limit = i64::try_from(remaining_draft_budget).unwrap_or(i64::MAX);
        connection.execute(
            "DELETE FROM uptime_draft_tests
             WHERE rowid IN (
                 SELECT rowid FROM uptime_draft_tests
                 WHERE state = 'interrupted'
                   AND NOT EXISTS (
                       SELECT 1 FROM uptime_draft_test_idempotency i
                       WHERE i.run_id = uptime_draft_tests.run_id
                         AND i.expires_at_unix_seconds > ?3
                   )
                   AND rowid NOT IN (
                       SELECT rowid FROM uptime_draft_tests
                       WHERE state = 'interrupted'
                       ORDER BY expires_at_unix_seconds DESC, rowid DESC
                       LIMIT ?1
                   )
                 ORDER BY expires_at_unix_seconds ASC, rowid ASC
                 LIMIT ?2
             )",
            params![
                max_tombstones,
                overflow_limit,
                i64::try_from(now_unix_seconds).unwrap_or(i64::MAX),
            ],
        )?
    };
    Ok(deleted_idempotency >= cap || deleted_drafts.saturating_add(deleted_overflow) >= cap)
}

fn draft_test_state_name(state: &DraftClusterTestState) -> &'static str {
    match state {
        DraftClusterTestState::Queued => "queued",
        DraftClusterTestState::Running => "running",
        DraftClusterTestState::Succeeded => "succeeded",
        DraftClusterTestState::Failed => "failed",
        DraftClusterTestState::Unsupported => "unsupported",
        DraftClusterTestState::Interrupted => "interrupted",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uptime_monitor::{MonitorTarget, ObserverPolicy, ObserverPolicyMode};

    fn sample_draft(created_at: u64, expires_at: u64) -> DraftClusterTest {
        DraftClusterTest {
            run_id: xp_test_fixtures::secondary_probe_run_id().to_owned(),
            target: MonitorTarget::Tcping {
                host: xp_test_fixtures::primary_host().to_owned(),
                port: 443,
            },
            observer_policy: ObserverPolicy {
                mode: ObserverPolicyMode::Include,
                node_ids: vec![xp_test_fixtures::primary_node_id().to_owned()],
            },
            observer_node_ids: vec![xp_test_fixtures::primary_node_id().to_owned()],
            coordinator_node_id: xp_test_fixtures::primary_node_id().to_owned(),
            state: DraftClusterTestState::Queued,
            created_at_unix_seconds: created_at,
            expires_at_unix_seconds: expires_at,
            observers: Vec::new(),
            reason: None,
        }
    }

    #[tokio::test]
    async fn reusing_expired_idempotency_key_past_batch_limit_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let caller = "caller-a";
        let target_key = "target-key";
        let old_run_id = xp_test_fixtures::primary_probe_run_id();
        let new_run_id = xp_test_fixtures::secondary_probe_run_id();

        {
            let mut runtime = handle.inner.lock().await;
            let tx = runtime.connection.transaction().unwrap();
            for index in 0..1_005_u64 {
                tx.execute(
                    "INSERT INTO uptime_draft_test_idempotency
                         (caller_fingerprint, key_hash, snapshot_hash, run_id,
                          expires_at_unix_seconds)
                     VALUES (?1, ?2, 'old-snap', ?3, ?4)",
                    params![
                        caller,
                        format!("older-{index:04}"),
                        old_run_id,
                        (now - 2_000 + index) as i64,
                    ],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO uptime_draft_test_idempotency
                     (caller_fingerprint, key_hash, snapshot_hash, run_id,
                      expires_at_unix_seconds)
                 VALUES (?1, ?2, 'old-snap', ?3, ?4)",
                params![caller, target_key, old_run_id, (now - 1) as i64],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let new_expiry = now + DRAFT_TEST_TTL_SECONDS;
        let run = sample_draft(now, new_expiry);
        let outcome = handle
            .create_draft_test_idempotent(&run, caller, Some(target_key), "new-snap", now)
            .await
            .unwrap();
        assert!(matches!(outcome, DraftTestCreateOutcome::Created(_)));

        let runtime = handle.inner.lock().await;
        let (stored_run_id, stored_expiry): (String, i64) = runtime
            .connection
            .query_row(
                "SELECT run_id, expires_at_unix_seconds
                 FROM uptime_draft_test_idempotency
                 WHERE caller_fingerprint = ?1 AND key_hash = ?2",
                params![caller, target_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored_run_id, new_run_id);
        assert_eq!(stored_expiry, new_expiry as i64);
    }

    #[test]
    fn cleanup_shares_draft_budget_with_overflow_and_reports_idempotency_cap() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let runtime = handle.inner.blocking_lock();
        for (run_id, expires_at, state) in [
            ("d-expired", now - 900, "succeeded"),
            ("d-int-1", now + 100, "interrupted"),
            ("d-int-2", now + 200, "interrupted"),
            ("d-int-3", now + 300, "interrupted"),
            ("d-running", now + 400, "running"),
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
        assert!(cleanup_expired_draft_tests_with_limits(&runtime.connection, now, 2, 2).unwrap());
        let remaining: Vec<String> = runtime
            .connection
            .prepare("SELECT run_id FROM uptime_draft_tests ORDER BY run_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(remaining, vec!["d-int-2", "d-int-3", "d-running"]);

        runtime
            .connection
            .execute("DELETE FROM uptime_draft_tests", [])
            .unwrap();
        for key in ["k1", "k2"] {
            runtime
                .connection
                .execute(
                    "INSERT INTO uptime_draft_test_idempotency
                         (caller_fingerprint, key_hash, snapshot_hash, run_id,
                          expires_at_unix_seconds)
                     VALUES ('caller', ?1, 'snap', 'r1', ?2)",
                    params![key, now as i64],
                )
                .unwrap();
        }
        assert!(cleanup_expired_draft_tests_with_limits(&runtime.connection, now, 2, 2).unwrap());
    }

    #[tokio::test]
    async fn overflow_cleanup_skips_unexpired_idempotency_and_retries_stay_safe() {
        let dir = tempfile::tempdir().unwrap();
        let handle = UptimeHandle::load(dir.path()).unwrap();
        let now = 200_000_u64;
        let caller = "caller-b";
        let key = "key-live";
        let referenced_id = xp_test_fixtures::primary_probe_run_id();
        let newer_id = xp_test_fixtures::secondary_probe_run_id();
        let expires_at = now + DRAFT_TEST_TTL_SECONDS;
        let mut referenced_run = sample_draft(now, expires_at);
        referenced_run.run_id = xp_test_fixtures::primary_probe_run_id().to_owned();
        referenced_run.state = DraftClusterTestState::Interrupted;
        let referenced_payload = serde_json::to_vec(&referenced_run).unwrap();
        {
            let runtime = handle.inner.lock().await;
            runtime
                .connection
                .execute(
                    "INSERT INTO uptime_draft_tests
                         (run_id, expires_at_unix_seconds, state, payload)
                     VALUES (?1, ?2, 'interrupted', ?3)",
                    params![referenced_id, expires_at as i64, referenced_payload],
                )
                .unwrap();
            for (run_id, exp) in [
                ("unreferenced-old", expires_at + 5),
                ("newest-int", expires_at + 10),
            ] {
                runtime
                    .connection
                    .execute(
                        "INSERT INTO uptime_draft_tests
                             (run_id, expires_at_unix_seconds, state, payload)
                         VALUES (?1, ?2, 'interrupted', X'7B7D')",
                        params![run_id, exp as i64],
                    )
                    .unwrap();
            }
            runtime
                .connection
                .execute(
                    "INSERT INTO uptime_draft_test_idempotency
                         (caller_fingerprint, key_hash, snapshot_hash, run_id,
                          expires_at_unix_seconds)
                     VALUES (?1, ?2, 'snap-same', ?3, ?4)",
                    params![caller, key, referenced_id, expires_at as i64],
                )
                .unwrap();
            cleanup_expired_draft_tests_with_limits(&runtime.connection, now, 2, 1).unwrap();
            let remaining: Vec<String> = runtime
                .connection
                .prepare("SELECT run_id FROM uptime_draft_tests ORDER BY run_id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(remaining, vec!["newest-int", referenced_id]);
        }

        // Same key + same snapshot returns the protected original run (single-run contract).
        let run = sample_draft(now, expires_at);
        let existing = handle
            .create_draft_test_idempotent(&run, caller, Some(key), "snap-same", now)
            .await
            .unwrap();
        assert!(matches!(
            existing,
            DraftTestCreateOutcome::Existing(ref found) if found.run_id == referenced_id
        ));

        // Even if an orphan idempotency row exists, conflict returns 409 and retry recovers.
        {
            let runtime = handle.inner.lock().await;
            runtime
                .connection
                .execute(
                    "DELETE FROM uptime_draft_tests WHERE run_id = ?1",
                    [referenced_id],
                )
                .unwrap();
        }
        let conflict = handle
            .create_draft_test_idempotent(&run, caller, Some(key), "snap-different", now)
            .await
            .unwrap();
        assert!(matches!(
            conflict,
            DraftTestCreateOutcome::IdempotencyConflict
        ));

        let recreated = handle
            .create_draft_test_idempotent(&run, caller, Some(key), "snap-same", now)
            .await
            .unwrap();
        assert!(matches!(recreated, DraftTestCreateOutcome::Created(_)));

        let runtime = handle.inner.lock().await;
        let stored_run_id: String = runtime
            .connection
            .query_row(
                "SELECT run_id FROM uptime_draft_test_idempotency
                 WHERE caller_fingerprint = ?1 AND key_hash = ?2",
                params![caller, key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_run_id, newer_id);
    }
}
