use std::fs;

use rusqlite::Connection;

use super::*;

fn snapshot(streams: &str) -> Vec<u8> {
    format!(
        concat!(
            r#"{{"receiver":{{"streams":{streams},"tombstones":[],"#,
            r#""quarantined_streams":[]}},"gaps":[],"revision":1}}"#
        ),
        streams = streams
    )
    .into_bytes()
}

fn stream_rows(connection: &Connection) -> Vec<(String, String)> {
    connection
        .prepare("SELECT source_node_id, stream FROM repository_receiver_streams ORDER BY ordinal")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn open_splits_inline_receiver_streams_and_merges_after_reopen() {
    let temporary = tempfile::tempdir().unwrap();
    let legacy = temporary.path().join("history/repository_replica.json");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(
        &legacy,
        snapshot(
            r#"[{"key":{"source_node_id":"a","stream":"s1"},"progress":{"last_sequence":1}},
                {"key":{"source_node_id":"b","stream":"s2"},"progress":{"last_sequence":2}}]"#,
        ),
    )
    .unwrap();

    let storage = HistoryStorage::open(temporary.path());
    assert!(storage.is_sqlite());
    let merged: serde_json::Value =
        serde_json::from_slice(&storage.read(REPOSITORY_REPLICA_KEY).unwrap().unwrap()).unwrap();
    assert_eq!(
        merged
            .pointer("/receiver/streams")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    {
        let backend = storage.lock_backend();
        let Backend::Sqlite(connection) = &*backend else {
            panic!("expected sqlite backend");
        };
        assert_eq!(
            stream_rows(connection),
            vec![
                ("a".to_owned(), "s1".to_owned()),
                ("b".to_owned(), "s2".to_owned())
            ]
        );
        let blob: Vec<u8> = connection
            .query_row(
                "SELECT payload FROM history_snapshots WHERE key = ?1",
                [REPOSITORY_REPLICA_KEY],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            serde_json::from_slice::<serde_json::Value>(&blob)
                .unwrap()
                .pointer("/receiver/streams")
                .is_none()
        );
    }
    storage
        .write(
            REPOSITORY_REPLICA_KEY,
            &snapshot(
                r#"[{"key":{"source_node_id":"a","stream":"s1"},"progress":{"last_sequence":3}}]"#,
            ),
        )
        .unwrap();
    drop(storage);

    let reopened = HistoryStorage::open(temporary.path());
    let merged: serde_json::Value =
        serde_json::from_slice(&reopened.read(REPOSITORY_REPLICA_KEY).unwrap().unwrap()).unwrap();
    let streams = merged
        .pointer("/receiver/streams")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].pointer("/progress/last_sequence").unwrap(), 3);
    let backend = reopened.lock_backend();
    let Backend::Sqlite(connection) = &*backend else {
        panic!("expected sqlite backend");
    };
    assert_eq!(
        stream_rows(connection),
        vec![("a".to_owned(), "s1".to_owned())]
    );
}
