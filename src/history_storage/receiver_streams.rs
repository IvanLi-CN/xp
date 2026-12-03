use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{REPOSITORY_REPLICA_KEY, Result, sqlite_error};

const TABLE: &str = "repository_receiver_streams";
const MIGRATION_MARKER: &str = "repository_receiver_streams_split_v1";

pub(super) fn ensure_schema(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS repository_receiver_streams (
                source_node_id TEXT NOT NULL,
                stream TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                payload BLOB NOT NULL,
                PRIMARY KEY (source_node_id, stream)
            );",
        )
        .map_err(sqlite_error)
}

/// Split the large `receiver.streams` array out of the control snapshot. Only streams whose
/// serialized state or order changed are upserted; removed streams are deleted. The returned
/// snapshot keeps `receiver.streams` as `[]` when there is no state and omits the key when rows
/// exist, so a pre-split binary fails closed.
pub(super) fn split(transaction: &rusqlite::Transaction<'_>, payload: &[u8]) -> Result<Vec<u8>> {
    let Some((mut value, entries)) = take_streams(payload)? else {
        return Ok(payload.to_vec());
    };
    let empty = entries.is_empty();
    let mut keys = Vec::with_capacity(entries.len());
    let mut rows = Vec::with_capacity(entries.len());
    for (ordinal, entry) in entries.into_iter().enumerate() {
        let Some(key) = stream_key(&entry) else {
            // A malformed entry must not partially split the snapshot.
            return Ok(payload.to_vec());
        };
        let body = serde_json::to_vec(&entry).map_err(|error| {
            sqlite_error(rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
        })?;
        keys.push(key.clone());
        rows.push((key, ordinal as i64, body));
    }

    let mut existing = transaction
        .prepare(&format!("SELECT source_node_id, stream FROM {TABLE}"))
        .map_err(sqlite_error)?;
    let existing_keys = existing
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sqlite_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sqlite_error)?;
    drop(existing);
    for key in existing_keys {
        if !keys.contains(&key) {
            transaction
                .execute(
                    &format!("DELETE FROM {TABLE} WHERE source_node_id = ?1 AND stream = ?2"),
                    params![key.0, key.1],
                )
                .map_err(sqlite_error)?;
        }
    }

    for ((source_node_id, stream), ordinal, body) in rows {
        let current: Option<(Vec<u8>, i64)> = transaction
            .query_row(
                &format!(
                    "SELECT payload, ordinal FROM {TABLE} WHERE source_node_id = ?1 AND stream = ?2"
                ),
                params![source_node_id, stream],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sqlite_error)?;
        if current.as_ref().is_some_and(|(payload, current_ordinal)| {
            payload.as_slice() == body.as_slice() && *current_ordinal == ordinal
        }) {
            continue;
        }
        transaction
            .execute(
                &format!(
                    "INSERT INTO {TABLE} (source_node_id, stream, ordinal, payload)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(source_node_id, stream)
                     DO UPDATE SET ordinal = excluded.ordinal, payload = excluded.payload"
                ),
                params![source_node_id, stream, ordinal, body],
            )
            .map_err(sqlite_error)?;
    }

    // A pre-split binary deserializes `SegmentReceiverCheckpoint.streams` as required. Remove the
    // key when state exists so an old binary fails closed instead of starting with an empty
    // receiver.
    // With no streams there is nothing to lose, so an empty array stays readable.
    if empty {
        if let Some(streams) = value.pointer_mut("/receiver/streams") {
            *streams = json!([]);
        }
    } else if let Some(receiver) = value.get_mut("receiver").and_then(Value::as_object_mut) {
        receiver.remove("streams");
    }
    serde_json::to_vec(&value)
        .map_err(|error| sqlite_error(rusqlite::Error::ToSqlConversionFailure(Box::new(error))))
}

pub(super) fn split_if_replica(
    transaction: &rusqlite::Transaction<'_>,
    key: &str,
    payload: &[u8],
) -> Result<Option<Vec<u8>>> {
    if key != REPOSITORY_REPLICA_KEY {
        return Ok(None);
    }
    split(transaction, payload).map(Some)
}

/// Merge the split stream rows back into a snapshot returned to the runtime.
pub(super) fn merge_if_replica(
    connection: &Connection,
    key: &str,
    payload: Option<Vec<u8>>,
) -> Result<Option<Vec<u8>>> {
    if key != REPOSITORY_REPLICA_KEY {
        return Ok(payload);
    }
    match payload {
        Some(bytes) => merge(connection, &bytes).map(Some),
        None => Ok(None),
    }
}

pub(super) fn merge(connection: &Connection, payload: &[u8]) -> Result<Vec<u8>> {
    let Ok(mut value) = serde_json::from_slice::<Value>(payload) else {
        return Ok(payload.to_vec());
    };
    let inline_nonempty = value
        .pointer("/receiver/streams")
        .and_then(Value::as_array)
        .is_some_and(|streams| !streams.is_empty());
    if inline_nonempty {
        return Ok(payload.to_vec());
    }
    let mut statement = connection
        .prepare(&format!(
            "SELECT payload FROM {TABLE} ORDER BY ordinal ASC, source_node_id, stream"
        ))
        .map_err(sqlite_error)?;
    let entries = statement
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .map_err(sqlite_error)?
        .map(|row| {
            let bytes = row.map_err(sqlite_error)?;
            serde_json::from_slice::<Value>(&bytes).map_err(|error| {
                sqlite_error(rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if entries.is_empty() {
        return Ok(payload.to_vec());
    }
    let Some(receiver) = value.get_mut("receiver").and_then(Value::as_object_mut) else {
        return Ok(payload.to_vec());
    };
    receiver.insert("streams".to_owned(), Value::Array(entries));
    serde_json::to_vec(&value)
        .map_err(|error| sqlite_error(rusqlite::Error::ToSqlConversionFailure(Box::new(error))))
}

/// Move an existing inline stream array into rows exactly once.
pub(super) fn migrate(connection: &mut Connection) -> Result<()> {
    let marker: Option<i64> = connection
        .query_row(
            "SELECT value FROM history_storage_meta WHERE key = ?1",
            [MIGRATION_MARKER],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)?;
    if marker.is_some() {
        return Ok(());
    }
    let payload: Option<Vec<u8>> = connection
        .query_row(
            "SELECT payload FROM history_snapshots WHERE key = ?1",
            [REPOSITORY_REPLICA_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_error)?;
    let Some(payload) = payload else {
        // No replica snapshot yet; a later JSON import must still be split on first open.
        return Ok(());
    };
    let has_streams = serde_json::from_slice::<Value>(&payload)
        .ok()
        .and_then(|value| {
            value
                .pointer("/receiver/streams")
                .and_then(Value::as_array)
                .map(|streams| !streams.is_empty())
        })
        .unwrap_or(false);
    if !has_streams {
        set_marker(connection)?;
        return Ok(());
    }
    let transaction = connection.transaction().map_err(sqlite_error)?;
    let split = split(&transaction, &payload)?;
    transaction
        .execute(
            "UPDATE history_snapshots SET payload = ?1 WHERE key = ?2",
            params![split, REPOSITORY_REPLICA_KEY],
        )
        .map_err(sqlite_error)?;
    transaction
        .execute(
            "INSERT OR REPLACE INTO history_storage_meta (key, value) VALUES (?1, 1)",
            [MIGRATION_MARKER],
        )
        .map_err(sqlite_error)?;
    transaction.commit().map_err(sqlite_error)
}

fn set_marker(connection: &Connection) -> Result<()> {
    connection
        .execute(
            "INSERT OR REPLACE INTO history_storage_meta (key, value) VALUES (?1, 1)",
            [MIGRATION_MARKER],
        )
        .map_err(sqlite_error)?;
    Ok(())
}

fn take_streams(payload: &[u8]) -> Result<Option<(Value, Vec<Value>)>> {
    let Ok(mut value) = serde_json::from_slice::<Value>(payload) else {
        return Ok(None);
    };
    let Some(streams) = value.pointer_mut("/receiver/streams") else {
        return Ok(None);
    };
    let Value::Array(entries) = streams else {
        return Ok(None);
    };
    let entries = std::mem::take(entries);
    Ok(Some((value, entries)))
}

fn stream_key(entry: &Value) -> Option<(String, String)> {
    Some((
        entry.pointer("/key/source_node_id")?.as_str()?.to_owned(),
        entry.pointer("/key/stream")?.as_str()?.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history_snapshots (
                     key TEXT PRIMARY KEY NOT NULL,
                     payload BLOB NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE history_storage_meta (
                     key TEXT PRIMARY KEY NOT NULL,
                     value INTEGER NOT NULL
                 );",
            )
            .unwrap();
        ensure_schema(&connection).unwrap();
        connection
    }

    fn snapshot(streams: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "receiver": {"streams": streams, "tombstones": {}, "quarantined_streams": []},
            "gaps": [],
            "revision": 1
        }))
        .unwrap()
    }

    fn write(connection: &mut Connection, payload: &[u8]) {
        let transaction = connection.transaction().unwrap();
        super::super::write_snapshot(&transaction, REPOSITORY_REPLICA_KEY, payload).unwrap();
        transaction.commit().unwrap();
    }

    fn stored(connection: &Connection) -> Value {
        let blob: Vec<u8> = connection
            .query_row(
                "SELECT payload FROM history_snapshots WHERE key = ?1",
                [REPOSITORY_REPLICA_KEY],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_slice(&blob).unwrap()
    }

    fn merged(connection: &Connection) -> Value {
        serde_json::from_slice(
            &merge(
                connection,
                &serde_json::to_vec(&stored(connection)).unwrap(),
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn stream_rows(connection: &Connection) -> Vec<(String, String)> {
        connection
            .prepare(&format!(
                "SELECT source_node_id, stream FROM {TABLE} ORDER BY ordinal"
            ))
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn write_snapshot_splits_and_merges_in_order() {
        let mut connection = database();
        write(
            &mut connection,
            &snapshot(json!([
                {"key": {"source_node_id": "a", "stream": "s1"}, "progress": {"last_sequence": 1}},
                {"key": {"source_node_id": "b", "stream": "s2"}, "progress": {"last_sequence": 2}}
            ])),
        );
        assert_eq!(
            stream_rows(&connection),
            vec![
                ("a".to_owned(), "s1".to_owned()),
                ("b".to_owned(), "s2".to_owned())
            ]
        );
        assert!(stored(&connection).pointer("/receiver/streams").is_none());
        let streams = merged(&connection);
        let streams = streams
            .pointer("/receiver/streams")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[1].pointer("/key/stream").unwrap(), "s2");
    }

    #[test]
    fn rewrite_updates_changed_stream_and_deletes_removed() {
        let mut connection = database();
        write(
            &mut connection,
            &snapshot(json!([
                {"key": {"source_node_id": "a", "stream": "s1"}, "progress": {"last_sequence": 1}},
                {"key": {"source_node_id": "b", "stream": "s2"}, "progress": {"last_sequence": 2}}
            ])),
        );
        write(
            &mut connection,
            &snapshot(json!([
                {"key": {"source_node_id": "a", "stream": "s1"}, "progress": {"last_sequence": 3}}
            ])),
        );
        assert_eq!(
            stream_rows(&connection),
            vec![("a".to_owned(), "s1".to_owned())]
        );
        let streams = merged(&connection);
        let streams = streams
            .pointer("/receiver/streams")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].pointer("/progress/last_sequence").unwrap(), 3);
    }

    #[test]
    fn empty_streams_stay_readable() {
        let mut connection = database();
        write(&mut connection, &snapshot(json!([])));
        assert!(
            stored(&connection)
                .pointer("/receiver/streams")
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(stream_rows(&connection).is_empty());
    }

    #[test]
    fn migrate_moves_inline_streams_once() {
        let mut connection = database();
        connection
            .execute(
                "INSERT INTO history_snapshots (key, payload, updated_at) VALUES (?1, ?2, 0)",
                params![
                    REPOSITORY_REPLICA_KEY,
                    snapshot(json!([
                        {"key": {"source_node_id": "a", "stream": "s1"}, "progress": {}}
                    ]))
                ],
            )
            .unwrap();
        migrate(&mut connection).unwrap();
        assert!(stored(&connection).pointer("/receiver/streams").is_none());
        assert_eq!(stream_rows(&connection).len(), 1);
        migrate(&mut connection).unwrap();
        assert_eq!(stream_rows(&connection).len(), 1);
    }

    #[test]
    fn migrate_does_not_mark_an_empty_database() {
        let mut connection = database();
        migrate(&mut connection).unwrap();
        let marker: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM history_storage_meta WHERE key = ?1",
                [MIGRATION_MARKER],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(marker, 0);
    }
}
