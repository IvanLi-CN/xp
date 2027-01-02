use rusqlite::{Connection, OptionalExtension};

pub(super) fn migrate_legacy_observation_payloads(
    connection: &Connection,
) -> Result<(), rusqlite::Error> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= 1 {
        return Ok(());
    }
    connection.execute(
        "UPDATE uptime_observations
         SET payload = CAST(
             json_remove(
                 json_set(CAST(payload AS TEXT), '$.outcome', 'unsupported'),
                 '$.error'
             ) AS BLOB
         )
         WHERE CASE
             WHEN json_valid(CAST(payload AS TEXT)) THEN
                 json_extract(CAST(payload AS TEXT), '$.outcome') = 'suspended'
                 OR json_extract(CAST(payload AS TEXT), '$.error') = 'capture_suspended'
             ELSE 0
         END",
        [],
    )?;
    connection.execute_batch("PRAGMA user_version = 1")?;
    Ok(())
}

pub(super) fn migrate_observation_idempotency(
    connection: &Connection,
) -> Result<(), rusqlite::Error> {
    let observations_schema: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'table' AND name = 'uptime_observations'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let gaps_schema: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'table' AND name = 'uptime_capture_gaps'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let coalesce_schema: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type = 'index' AND name = 'uptime_capture_gaps_coalesce'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let legacy_pending: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM sqlite_master
             WHERE type = 'index' AND name IN (
                 'uptime_observations_pending', 'uptime_capture_gaps_pending'
             ) LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let rebuild_observations = observations_schema.as_deref().is_some_and(|schema| {
        schema.contains("enqueued")
            || schema.contains(
                "UNIQUE (monitor_id, revision, observer_node_id, slot_unix_seconds, ad_hoc)",
            )
    });
    let rebuild_gaps = gaps_schema
        .as_deref()
        .is_some_and(|schema| schema.contains("enqueued"));
    let coalesce_has_enqueued = coalesce_schema
        .as_deref()
        .is_some_and(|schema| schema.contains("enqueued"));
    if !rebuild_observations && !rebuild_gaps && !coalesce_has_enqueued && legacy_pending.is_none()
    {
        return Ok(());
    }

    let mut sql = String::from(
        "BEGIN IMMEDIATE;
         DROP INDEX IF EXISTS uptime_observations_pending;
         DROP INDEX IF EXISTS uptime_capture_gaps_pending;",
    );
    if rebuild_observations {
        sql.push_str(
            "
            DROP TABLE IF EXISTS uptime_observations_rebuilt;
            CREATE TABLE uptime_observations_rebuilt (
                id TEXT PRIMARY KEY,
                monitor_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                observer_node_id TEXT NOT NULL,
                slot_unix_seconds INTEGER NOT NULL,
                observed_at_unix_seconds INTEGER NOT NULL,
                ad_hoc INTEGER NOT NULL,
                payload BLOB NOT NULL
            );
            INSERT INTO uptime_observations_rebuilt
                SELECT id, monitor_id, revision, observer_node_id, slot_unix_seconds,
                       observed_at_unix_seconds, ad_hoc, payload
                FROM uptime_observations;
            DROP TABLE uptime_observations;
            ALTER TABLE uptime_observations_rebuilt RENAME TO uptime_observations;
            CREATE UNIQUE INDEX uptime_observations_scheduled_slot
                ON uptime_observations
                (monitor_id, revision, observer_node_id, slot_unix_seconds)
                WHERE ad_hoc = 0;
            CREATE INDEX uptime_observations_retention
                ON uptime_observations (observed_at_unix_seconds, id);
            CREATE INDEX uptime_observations_monitor_history
                ON uptime_observations (monitor_id, observed_at_unix_seconds, id);
            CREATE INDEX uptime_observations_local_slot
                ON uptime_observations (monitor_id, observer_node_id, slot_unix_seconds)
                WHERE ad_hoc = 0;",
        );
    }
    if rebuild_gaps {
        sql.push_str(
            "
            DROP TABLE IF EXISTS uptime_capture_gaps_rebuilt;
            CREATE TABLE uptime_capture_gaps_rebuilt (
                id TEXT PRIMARY KEY,
                monitor_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                observer_node_id TEXT NOT NULL,
                interval_seconds INTEGER NOT NULL,
                observer_set_node_ids_json BLOB NOT NULL,
                start_slot_unix_seconds INTEGER NOT NULL,
                end_slot_unix_seconds INTEGER NOT NULL
            );
            INSERT INTO uptime_capture_gaps_rebuilt
                SELECT id, monitor_id, revision, observer_node_id, interval_seconds,
                       observer_set_node_ids_json, start_slot_unix_seconds,
                       end_slot_unix_seconds
                FROM uptime_capture_gaps;
            DROP TABLE uptime_capture_gaps;
            ALTER TABLE uptime_capture_gaps_rebuilt RENAME TO uptime_capture_gaps;
            CREATE INDEX uptime_capture_gaps_retention
                ON uptime_capture_gaps (end_slot_unix_seconds, id);
            CREATE INDEX uptime_capture_gaps_local_slot
                ON uptime_capture_gaps
                (monitor_id, observer_node_id, start_slot_unix_seconds, end_slot_unix_seconds);",
        );
    }
    if rebuild_gaps || coalesce_has_enqueued {
        sql.push_str(
            "
            DROP INDEX IF EXISTS uptime_capture_gaps_coalesce;
            CREATE INDEX uptime_capture_gaps_coalesce
                ON uptime_capture_gaps
                (monitor_id, revision, observer_node_id, interval_seconds,
                 end_slot_unix_seconds);",
        );
    }
    sql.push_str("\nCOMMIT;");
    connection.execute_batch(&sql)
}
