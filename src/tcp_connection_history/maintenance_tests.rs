use std::collections::BTreeMap;

use chrono::{TimeZone, Utc};
use rusqlite::Connection;

use super::{
    ConnectionClass, FullSiteMinuteSample, STORE_FILE, TcpConnectionHistoryStore,
    persist_connections_minute, persist_connections_minute_with_budget,
};
use crate::{
    sqlite_maintenance::DRAIN_VACUUM_PAGES, tcp_connection_history::test_support::legacy_usage,
};

const AUTO_VACUUM_INCREMENTAL: i64 = 2;
const TEST_BUDGET_GUARD_THRESHOLD: u64 = 3 * 1024 * 1024 * 80;

fn sample_for(endpoint: &str) -> FullSiteMinuteSample {
    let mut counts = BTreeMap::new();
    counts.insert((ConnectionClass::Inbound, endpoint.to_owned()), 2);
    FullSiteMinuteSample::new(counts, false, false, vec![ConnectionClass::Inbound])
}

#[test]
fn tcp_connection_history_store_uses_incremental_vacuum_and_converts_legacy() {
    let node = xp_test_fixtures::label_node1_variant2();
    let endpoint = xp_test_fixtures::endpoint_fixtureinline_a();

    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh_store = TcpConnectionHistoryStore::open(fresh_dir.path()).unwrap();
    assert_eq!(
        fresh_store
            .conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        AUTO_VACUUM_INCREMENTAL
    );
    assert_eq!(
        fresh_store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap()
            .to_ascii_lowercase(),
        "wal"
    );
    assert_eq!(
        fresh_store
            .conn
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        256
    );
    assert_eq!(
        fresh_store
            .conn
            .query_row("PRAGMA journal_size_limit", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1024 * 1024
    );
    drop(fresh_store);

    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let legacy_conn = Connection::open(&legacy_path).unwrap();
    let minute = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
    legacy_conn
        .execute_batch(
            "CREATE TABLE minute_header (
                node_id TEXT NOT NULL,
                minute_unix INTEGER NOT NULL,
                total INTEGER NOT NULL,
                truncated INTEGER NOT NULL,
                partial INTEGER NOT NULL,
                classes_observed TEXT NOT NULL,
                PRIMARY KEY (node_id, minute_unix)
            );",
        )
        .unwrap();
    legacy_conn
        .execute(
            "INSERT INTO minute_header
                 (node_id, minute_unix, total, truncated, partial, classes_observed)
             VALUES (?1, ?2, 7, 0, 0, '[\"inbound\"]')",
            rusqlite::params![node, (minute - chrono::Duration::minutes(1)).timestamp()],
        )
        .unwrap();
    drop(legacy_conn);

    let sample = sample_for(endpoint);
    let prior_legacy = legacy_usage(minute - chrono::Duration::minutes(1));
    assert!(
        persist_connections_minute(
            legacy_dir.path(),
            node,
            minute,
            &prior_legacy,
            Some(&sample)
        )
        .unwrap()
    );

    let check = TcpConnectionHistoryStore::open(legacy_dir.path()).unwrap();
    assert_eq!(
        check
            .conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        AUTO_VACUUM_INCREMENTAL
    );
    let preserved = check
        .load_minutes(node, minute - chrono::Duration::minutes(1), minute)
        .unwrap();
    assert_eq!(preserved.len(), 2);
    assert_eq!(preserved[0].total, 7);
}

#[test]
fn persist_connections_minute_reclaims_bloated_store_above_budget_guard() {
    let node = xp_test_fixtures::label_node1_variant2();
    let endpoint = xp_test_fixtures::endpoint_fixtureinline_a();
    let minute = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
    let legacy = legacy_usage(minute);
    let sample = sample_for(endpoint);

    // Case 1: Legacy NONE store bloated past threshold recovers and converts to INCREMENTAL.
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_path = legacy_dir.path().join(STORE_FILE);
    let conn = Connection::open(&legacy_path).unwrap();
    conn.execute_batch("BEGIN; CREATE TABLE scratch(payload BLOB NOT NULL);")
        .unwrap();
    for _ in 0..5 {
        conn.execute("INSERT INTO scratch VALUES(zeroblob(1048576))", [])
            .unwrap();
    }
    conn.execute_batch("DROP TABLE scratch; COMMIT;").unwrap();
    drop(conn);

    let before = TcpConnectionHistoryStore::open(legacy_dir.path())
        .unwrap()
        .raw_bytes()
        .unwrap();
    assert!(before.saturating_mul(100) >= TEST_BUDGET_GUARD_THRESHOLD);

    assert!(
        persist_connections_minute_with_budget(
            legacy_dir.path(),
            node,
            minute,
            &legacy,
            Some(&sample),
            TEST_BUDGET_GUARD_THRESHOLD,
        )
        .unwrap()
    );
    let after_store = TcpConnectionHistoryStore::open(legacy_dir.path()).unwrap();
    assert_eq!(
        after_store
            .conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        AUTO_VACUUM_INCREMENTAL
    );
    let after = after_store.raw_bytes().unwrap();
    assert!(
        after.saturating_mul(100) < TEST_BUDGET_GUARD_THRESHOLD,
        "expected bloat reclaimed: before={before}, after={after}"
    );
    drop(after_store);

    // Case 2: INCREMENTAL store above threshold drains DRAIN_VACUUM_PAGES and still rejects.
    let inc_dir = tempfile::tempdir().unwrap();
    let mut inc_store = TcpConnectionHistoryStore::open(inc_dir.path()).unwrap();
    inc_store.import_legacy(node, &legacy).unwrap();
    inc_store
        .conn
        .execute_batch("BEGIN; CREATE TABLE scratch(payload BLOB NOT NULL);")
        .unwrap();
    for _ in 0..5 {
        inc_store
            .conn
            .execute("INSERT INTO scratch VALUES(zeroblob(1048576))", [])
            .unwrap();
    }
    inc_store
        .conn
        .execute_batch("DROP TABLE scratch; COMMIT;")
        .unwrap();
    let free_before: u32 = inc_store
        .conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert!(inc_store.raw_bytes().unwrap().saturating_mul(100) >= TEST_BUDGET_GUARD_THRESHOLD);
    drop(inc_store);

    assert!(
        !persist_connections_minute_with_budget(
            inc_dir.path(),
            node,
            minute,
            &legacy,
            Some(&sample),
            TEST_BUDGET_GUARD_THRESHOLD,
        )
        .unwrap()
    );
    let after_inc = TcpConnectionHistoryStore::open(inc_dir.path()).unwrap();
    let free_after: u32 = after_inc
        .conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        free_before.saturating_sub(free_after),
        DRAIN_VACUUM_PAGES,
        "expected exactly {DRAIN_VACUUM_PAGES} freed: before={free_before}, after={free_after}"
    );
}

#[test]
fn persist_connections_minute_reclaims_at_most_64_pages_on_regular_write() {
    let node = xp_test_fixtures::label_node1_variant2();
    let endpoint = xp_test_fixtures::endpoint_fixtureinline_a();
    let minute = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
    let legacy = legacy_usage(minute);
    let sample = sample_for(endpoint);

    let dir = tempfile::tempdir().unwrap();
    let store = TcpConnectionHistoryStore::open(dir.path()).unwrap();
    store
        .conn
        .execute_batch(
            "BEGIN;
             CREATE TABLE scratch(payload BLOB NOT NULL);
             INSERT INTO scratch VALUES(zeroblob(1048576));
             DROP TABLE scratch;
             COMMIT;",
        )
        .unwrap();
    let free_before: u32 = store
        .conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert!(free_before > 128);
    drop(store);

    assert!(persist_connections_minute(dir.path(), node, minute, &legacy, Some(&sample)).unwrap());
    let after = TcpConnectionHistoryStore::open(dir.path()).unwrap();
    let free_after: u32 = after
        .conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    assert!(
        free_after > 0 && free_after < free_before,
        "expected bounded freelist drop: before={free_before}, after={free_after}"
    );
    assert!(
        free_before.saturating_sub(free_after) <= 64,
        "expected single 64-page reclaim: before={free_before}, after={free_after}"
    );
}
