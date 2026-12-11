use super::*;

#[tokio::test]
async fn borrowed_wal_preserves_durable_format_and_reopens() {
    let temporary = tempfile::tempdir().unwrap();
    let store = FileLogStore::open(temporary.path(), 1).await.unwrap();
    let node = JsonSnapshotStore::load_or_init(test_store_init(temporary.path()))
        .unwrap()
        .list_nodes()[0]
        .clone();
    {
        let mut inner = store.inner.lock().await;
        inner.last_purged_log_id = Some(LogId::new(openraft::CommittedLeaderId::new(1, 1), 1));
        for index in 2..34 {
            inner.entries.insert(
                index,
                build_entry(
                    DesiredStateCommand::UpsertNode {
                        node: node.clone(),
                        join_session: None,
                    },
                    index,
                ),
            );
        }
    }
    store.persist_wal().await.unwrap();
    let base: PersistedWal = serde_json::from_slice(
        &std::fs::read(
            &store
                .paths
                .wal_base_path(store.inner.lock().await.generation),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(base.entries.len(), 32);
    assert!(base.generation > 0);
    assert!(
        std::fs::read(&store.paths.wal_json)
            .unwrap()
            .starts_with(b"xp-wal-v2 ")
    );
    drop(store);
    let reopened = FileLogStore::open(temporary.path(), 1).await.unwrap();
    let inner = reopened.inner.lock().await;
    assert_eq!(inner.entries.len(), 32);
    assert_eq!(inner.entries.first_key_value().unwrap().0, &2);
    assert_eq!(inner.entries.last_key_value().unwrap().0, &33);
    assert_eq!(inner.last_purged_log_id.unwrap().index, 1);
}

#[tokio::test]
async fn failed_owned_wal_write_keeps_previous_file() {
    let temporary = tempfile::tempdir().unwrap();
    let store = FileLogStore::open(temporary.path(), 1).await.unwrap();
    store.persist_wal().await.unwrap();
    let previous = std::fs::read(&store.paths.wal_json).unwrap();
    let blocked = store.paths.wal_json.with_extension("tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert!(store.persist_wal().await.is_err());
    assert_eq!(std::fs::read(&store.paths.wal_json).unwrap(), previous);
    std::fs::remove_dir(&blocked).unwrap();
    let reopened = FileLogStore::open(temporary.path(), 1).await.unwrap();
    assert!(reopened.inner.lock().await.entries.is_empty());
}

#[tokio::test]
async fn append_records_leave_the_compacted_base_untouched() {
    let temporary = tempfile::tempdir().unwrap();
    let store = FileLogStore::open(temporary.path(), 1).await.unwrap();
    let node = JsonSnapshotStore::load_or_init(test_store_init(temporary.path()))
        .unwrap()
        .list_nodes()[0]
        .clone();
    let base_before = std::fs::read(
        &store
            .paths
            .wal_base_path(store.inner.lock().await.generation),
    )
    .unwrap();
    let generation = store.inner.lock().await.generation;
    append_wal_record(
        &store.paths.wal_json,
        &WalRecord::Append {
            generation,
            entries: vec![build_entry(
                DesiredStateCommand::UpsertNode {
                    node,
                    join_session: None,
                },
                2,
            )],
        },
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(
            &store
                .paths
                .wal_base_path(store.inner.lock().await.generation)
        )
        .unwrap(),
        base_before
    );
    assert!(std::fs::metadata(&store.paths.wal_json).unwrap().len() < 1024);
    drop(store);

    let reopened = FileLogStore::open(temporary.path(), 1).await.unwrap();
    assert_eq!(reopened.inner.lock().await.entries.len(), 1);
}

#[tokio::test]
async fn legacy_wal_is_compacted_and_fails_closed_for_pre_split_readers() {
    let temporary = tempfile::tempdir().unwrap();
    let paths = StorePaths::new(temporary.path());
    paths.ensure_dirs().unwrap();
    let node = JsonSnapshotStore::load_or_init(test_store_init(temporary.path()))
        .unwrap()
        .list_nodes()[0]
        .clone();
    write_json(
        &paths.wal_json,
        &PersistedWal {
            last_purged_log_id: None,
            entries: vec![build_entry(
                DesiredStateCommand::UpsertNode {
                    node,
                    join_session: None,
                },
                2,
            )],
            generation: 0,
        },
    )
    .await
    .unwrap();

    let store = FileLogStore::open(temporary.path(), 1).await.unwrap();
    assert_eq!(store.inner.lock().await.entries.len(), 1);
    assert!(paths.wal_base_path(1).exists());
    assert!(
        serde_json::from_slice::<PersistedWal>(&std::fs::read(&paths.wal_json).unwrap()).is_err()
    );
}

#[tokio::test]
async fn legacy_log_json_left_after_base_rename_is_recovered() {
    let temporary = tempfile::tempdir().unwrap();
    let store = FileLogStore::open(temporary.path(), 1).await.unwrap();
    let paths = store.paths.clone();
    drop(store);
    // Simulate a crash after the generation base was written but before log.json was reset.
    write_json(
        &paths.wal_json,
        &PersistedWal {
            last_purged_log_id: None,
            entries: Vec::new(),
            generation: 0,
        },
    )
    .await
    .unwrap();

    let reopened = FileLogStore::open(temporary.path(), 1).await.unwrap();
    assert!(reopened.inner.lock().await.entries.is_empty());
    assert!(
        std::fs::read(&paths.wal_json)
            .unwrap()
            .starts_with(b"xp-wal-v2 ")
    );
}
