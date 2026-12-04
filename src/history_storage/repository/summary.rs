use super::*;
use sha2::Digest as _;

pub(in crate::state::history_storage) fn ensure_sequence_summary_digest_version(
    connection: &Connection,
) -> Result<()> {
    let mut statement = connection
        .prepare("PRAGMA table_info(repository_history_sequence_summary_blocks)")
        .map_err(sqlite_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sqlite_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sqlite_error)?;
    if !columns.iter().any(|column| column == "digest_version") {
        connection
            .execute(
                "ALTER TABLE repository_history_sequence_summary_blocks
                 ADD COLUMN digest_version INTEGER NOT NULL DEFAULT 2",
                [],
            )
            .map_err(sqlite_error)?;
    }
    Ok(())
}

pub(in crate::state::history_storage) fn ensure_sequence_summary_rebuild_columns(
    connection: &Connection,
) -> Result<()> {
    let mut statement = connection
        .prepare("PRAGMA table_info(repository_history_sequence_summary_blocks)")
        .map_err(sqlite_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sqlite_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sqlite_error)?;
    for (name, definition) in [
        ("dirty_at", "INTEGER NOT NULL DEFAULT 0"),
        ("append_only", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !columns.iter().any(|column| column == name) {
            connection
                .execute(
                    &format!(
                        "ALTER TABLE repository_history_sequence_summary_blocks
                         ADD COLUMN {name} {definition}"
                    ),
                    [],
                )
                .map_err(sqlite_error)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepositoryHistorySequenceSummaryBlock {
    pub(crate) source_node_id: String,
    pub(crate) source_epoch: u64,
    pub(crate) stream: String,
    pub(crate) block_index: u64,
    pub(crate) first_sequence: u64,
    pub(crate) last_sequence: u64,
    pub(crate) record_count: u64,
    pub(crate) digest: [u8; 32],
}
type SequenceSummaryMigrationPage = (
    Vec<(String, u64, String, u64)>,
    Option<RepositoryHistoryCompactionCursor>,
    bool,
);

impl HistoryStorage {
    pub(crate) fn repository_history_sequence_summary_migration_page(
        &self,
        after: Option<&RepositoryHistoryCompactionCursor>,
        limit: usize,
    ) -> Result<SequenceSummaryMigrationPage> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok((Vec::new(), None, true));
        };
        let mut statement = connection
            .prepare(if after.is_some() {
                "SELECT source_node_id, source_epoch, stream, sequence
                       FROM repository_history_records
                      WHERE is_tombstone = 0
                        AND (source_node_id, source_epoch, stream, sequence)
                            > (?1, ?2, ?3, ?4)
                      ORDER BY source_node_id, source_epoch, stream, sequence
                      LIMIT ?5"
            } else {
                "SELECT source_node_id, source_epoch, stream, sequence
                       FROM repository_history_records
                      WHERE is_tombstone = 0
                      ORDER BY source_node_id, source_epoch, stream, sequence
                      LIMIT ?1"
            })
            .map_err(sqlite_error)?;
        let mut rows = if let Some(after) = after {
            statement
                .query(params![
                    after.source_node_id,
                    durable_i64(after.source_epoch, "summary migration epoch")?,
                    after.stream,
                    durable_i64(after.sequence, "summary migration sequence")?,
                    durable_i64(limit as u64, "summary migration limit")?
                ])
                .map_err(sqlite_error)?
        } else {
            statement
                .query(params![durable_i64(
                    limit as u64,
                    "summary migration limit"
                )?])
                .map_err(sqlite_error)?
        };
        let mut blocks = Vec::new();
        let mut row_count = 0usize;
        let mut last = None;
        while let Some(row) = rows.next().map_err(sqlite_error)? {
            let source = row.get::<_, String>(0).map_err(sqlite_error)?;
            let epoch = checked_u64(row.get::<_, i64>(1).map_err(sqlite_error)?, 1)
                .map_err(sqlite_error)?;
            let stream = row.get::<_, String>(2).map_err(sqlite_error)?;
            let sequence = checked_u64(row.get::<_, i64>(3).map_err(sqlite_error)?, 3)
                .map_err(sqlite_error)?;
            row_count = row_count.saturating_add(1);
            blocks.push((source.clone(), epoch, stream.clone(), sequence / 4096));
            last = Some(RepositoryHistoryCompactionCursor {
                observed_start_unix_seconds: 0,
                source_node_id: source,
                source_epoch: epoch,
                stream,
                sequence,
            });
        }
        drop(rows);
        drop(statement);
        blocks.sort();
        blocks.dedup();
        Ok((blocks, last, row_count < limit))
    }

    pub(crate) fn mark_repository_history_sequence_summary_blocks_dirty(
        &self,
        blocks: &[(String, u64, String, u64)],
    ) -> Result<()> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(());
        };
        let transaction = connection.transaction().map_err(sqlite_error)?;
        for (source_node_id, source_epoch, stream, block_index) in blocks {
            transaction
                .execute(
                    "INSERT INTO repository_history_sequence_summary_blocks
                       (source_node_id, source_epoch, stream, block_index, first_sequence,
                        last_sequence, record_count, digest, dirty, dirty_at, append_only)
                     VALUES (?1, ?2, ?3, ?4, 0, 0, 0, zeroblob(32), 1, unixepoch(), 0)
                     ON CONFLICT(source_node_id, source_epoch, stream, block_index)
                     DO UPDATE SET dirty = 1, append_only = 0,
                       dirty_at = CASE WHEN dirty = 0 THEN unixepoch() ELSE dirty_at END",
                    params![
                        source_node_id,
                        durable_i64(*source_epoch, "summary seed source epoch")?,
                        stream,
                        durable_i64(*block_index, "summary seed block index")?
                    ],
                )
                .map_err(sqlite_error)?;
        }
        transaction.commit().map_err(sqlite_error)
    }

    pub(crate) fn mark_all_repository_history_sequence_summary_blocks_dirty(&self) -> Result<()> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(());
        };
        connection
            .execute(
                "UPDATE repository_history_sequence_summary_blocks
                SET dirty = 1, append_only = 0,
                    dirty_at = CASE WHEN dirty = 0 THEN unixepoch() ELSE dirty_at END
                  WHERE (dirty = 0 OR append_only != 0)
                    AND digest_version = 3 AND length(digest) = 33",
                [],
            )
            .map_err(sqlite_error)?;
        Ok(())
    }

    pub(crate) fn repository_history_sequence_summary_block_counts(
        &self,
    ) -> Result<(usize, usize)> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok((0, 0));
        };
        connection
            .query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE
                            WHEN dirty != 0 OR digest_version != 3 OR length(digest) != 33
                            THEN 1 ELSE 0 END), 0)
                   FROM repository_history_sequence_summary_blocks",
                [],
                |row| {
                    Ok((
                        usize::try_from(row.get::<_, i64>(0)?).unwrap_or(usize::MAX),
                        usize::try_from(row.get::<_, i64>(1)?).unwrap_or(usize::MAX),
                    ))
                },
            )
            .map_err(sqlite_error)
    }

    pub(crate) fn repository_history_dirty_sequence_summary_blocks(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, u64, String, u64)>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare(
                "SELECT source_node_id, source_epoch, stream, block_index
                   FROM repository_history_sequence_summary_blocks
                  WHERE dirty != 0 OR digest_version != 3 OR length(digest) != 33
                  ORDER BY dirty_at, source_node_id, source_epoch, stream, block_index
                  LIMIT ?1",
            )
            .map_err(sqlite_error)?;
        statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                Ok((
                    row.get(0)?,
                    u64::try_from(row.get::<_, i64>(1)?).unwrap_or(u64::MAX),
                    row.get(2)?,
                    u64::try_from(row.get::<_, i64>(3)?).unwrap_or(u64::MAX),
                ))
            })
            .map_err(sqlite_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sqlite_error)
    }

    pub(crate) fn repository_history_rebuildable_sequence_summary_blocks(
        &self,
        limit: usize,
        quiet_seconds: u64,
    ) -> Result<Vec<(String, u64, String, u64)>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare(
                "SELECT source_node_id, source_epoch, stream, block_index
                   FROM repository_history_sequence_summary_blocks
                  WHERE (dirty != 0 OR digest_version != 3 OR length(digest) != 33)
                    AND (dirty = 0 OR digest_version != 3 OR length(digest) != 33
                         OR dirty_at <= unixepoch() - ?2)
                         OR append_only = 0 OR dirty_at <= unixepoch() - ?2)
                  ORDER BY dirty_at, source_node_id, source_epoch, stream, block_index
                  LIMIT ?1",
            )
            .map_err(sqlite_error)?;
        statement
            .query_map(
                [
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    i64::try_from(quiet_seconds).unwrap_or(i64::MAX),
                ],
                |row| {
                    Ok((
                        row.get(0)?,
                        u64::try_from(row.get::<_, i64>(1)?).unwrap_or(u64::MAX),
                        row.get(2)?,
                        u64::try_from(row.get::<_, i64>(3)?).unwrap_or(u64::MAX),
                    ))
                },
            )
            .map_err(sqlite_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sqlite_error)
    }

    pub(crate) fn rebuild_repository_history_sequence_summary_block(
        &self,
        source_node_id: &str,
        source_epoch: u64,
        stream: &str,
        block_index: u64,
    ) -> Result<()> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(());
        };
        let source_epoch_i64 = durable_i64(source_epoch, "summary block source epoch")?;
        let block_index_i64 = durable_i64(block_index, "summary block index")?;
        let first = block_index.saturating_mul(4096);
        let last = first.saturating_add(4095);
        let transaction = connection.transaction().map_err(sqlite_error)?;
        let existing = transaction
            .query_row(
                "SELECT first_sequence, last_sequence, record_count, digest, dirty,
                        append_only, digest_version
                   FROM repository_history_sequence_summary_blocks
                  WHERE source_node_id = ?1 AND source_epoch = ?2 AND stream = ?3
                    AND block_index = ?4",
                params![source_node_id, source_epoch_i64, stream, block_index_i64],
                |row| {
                    Ok((
                        checked_u64(row.get::<_, i64>(0)?, 0)?,
                        checked_u64(row.get::<_, i64>(1)?, 1)?,
                        checked_u64(row.get::<_, i64>(2)?, 2)?,
                        row.get::<_, Vec<u8>>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(sqlite_error)?;
        let mut root = [0u8; 32];
        let mut first_sequence = None;
        let mut last_sequence = None;
        let mut record_count = 0u64;
        let mut scan_after = first;
        let mut append_rebuild = false;
        match existing {
            Some((
                stored_first,
                stored_last,
                stored_count,
                digest,
                dirty,
                stored_append_only,
                digest_version,
            )) if dirty == 1
                && stored_append_only == 1
                && digest_version == 3
                && digest.len() == 33
                && (first..last).contains(&stored_last) =>
            {
                append_rebuild = true;
                root.copy_from_slice(&digest[1..]);
                first_sequence = Some(stored_first);
                last_sequence = Some(stored_last);
                record_count = stored_count;
                scan_after = stored_last.saturating_add(1);
            }
            _ => {}
        }
        let mut statement = transaction
            .prepare(
                "SELECT source_node_id, source_epoch, stream, sequence, subject_node_id,
                        observer_node_id, schema_id, schema_version, record_key,
                        observed_start, observed_end, received_at, aggregate_complete,
                        aggregate_start, aggregate_end, payload
                   FROM repository_history_records
                  WHERE is_tombstone = 0
                    AND source_node_id = ?1 AND source_epoch = ?2 AND stream = ?3
                    AND sequence BETWEEN ?4 AND ?5
                    AND sequence >= ?6
                  ORDER BY sequence",
            )
            .map_err(sqlite_error)?;
        let mut rows = statement
            .query(params![
                source_node_id,
                source_epoch_i64,
                stream,
                durable_i64(first, "summary block first")?,
                durable_i64(last, "summary block last")?,
                durable_i64(scan_after, "summary block scan after")?
            ])
            .map_err(sqlite_error)?;
        let mut scanned = 0usize;
        while let Some(row) = rows.next().map_err(sqlite_error)? {
            let sequence = checked_u64(row.get::<_, i64>(3).map_err(sqlite_error)?, 3)
                .map_err(sqlite_error)?;
            scanned = scanned.saturating_add(1);
            if !(first..=last).contains(&sequence)
                || last_sequence.is_some_and(|previous| sequence <= previous)
            {
                return Err(HistoryStorageError(
                    "invalid sequence summary row ordering".to_owned(),
                ));
            }
            let source = row.get::<_, String>(0).map_err(sqlite_error)?;
            let epoch = checked_u64(row.get::<_, i64>(1).map_err(sqlite_error)?, 1)
                .map_err(sqlite_error)?;
            let stream_name = row.get::<_, String>(2).map_err(sqlite_error)?;
            let subject = row.get::<_, String>(4).map_err(sqlite_error)?;
            let observer = row.get::<_, String>(5).map_err(sqlite_error)?;
            let schema = row.get::<_, String>(6).map_err(sqlite_error)?;
            let version = checked_u32(row.get::<_, i64>(7).map_err(sqlite_error)?, 7)
                .map_err(sqlite_error)?;
            let key = row.get::<_, Vec<u8>>(8).map_err(sqlite_error)?;
            let observed = checked_u64(row.get::<_, i64>(9).map_err(sqlite_error)?, 9)
                .map_err(sqlite_error)?;
            let observed_end = checked_u64(row.get::<_, i64>(10).map_err(sqlite_error)?, 10)
                .map_err(sqlite_error)?;
            let aggregate_complete = row
                .get::<_, Option<i64>>(12)
                .map_err(sqlite_error)?
                .map(|value| value != 0);
            let aggregate_start = row
                .get::<_, Option<i64>>(13)
                .map_err(sqlite_error)?
                .map(|value| checked_u64(value, 13))
                .transpose()
                .map_err(sqlite_error)?;
            let aggregate_end = row
                .get::<_, Option<i64>>(14)
                .map_err(sqlite_error)?
                .map(|value| checked_u64(value, 14))
                .transpose()
                .map_err(sqlite_error)?;
            let payload = payload_codec::decode_column(row, 15).map_err(sqlite_error)?;
            let payload = canonical_sequence_summary_payload(
                &payload,
                &source,
                epoch,
                &stream_name,
                sequence,
            );
            let mut leaf = sha2::Sha256::new();
            leaf.update(b"xp-history-repository-sequence-leaf-v3\0");
            hash_field(&mut leaf, source.as_bytes());
            leaf.update(epoch.to_be_bytes());
            hash_field(&mut leaf, stream_name.as_bytes());
            leaf.update(sequence.to_be_bytes());
            hash_field(&mut leaf, subject.as_bytes());
            hash_field(&mut leaf, observer.as_bytes());
            hash_field(&mut leaf, schema.as_bytes());
            leaf.update(version.to_be_bytes());
            hash_field(&mut leaf, &key);
            leaf.update(observed.to_be_bytes());
            leaf.update(observed_end.to_be_bytes());
            hash_optional_bool(&mut leaf, aggregate_complete);
            hash_optional_u64(&mut leaf, aggregate_start);
            hash_optional_u64(&mut leaf, aggregate_end);
            hash_field(&mut leaf, &payload);
            let leaf: [u8; 32] = leaf.finalize().into();
            let mut node = sha2::Sha256::new();
            node.update(b"xp-history-repository-sequence-node-v3\0");
            node.update(root);
            node.update(leaf);
            root = node.finalize().into();
            first_sequence.get_or_insert(sequence);
            last_sequence = Some(sequence);
            record_count = record_count.saturating_add(1);
        }
        drop(rows);
        drop(statement);
        if append_rebuild && scanned == 0 {
            transaction
                .execute(
                    "UPDATE repository_history_sequence_summary_blocks
                        SET dirty = 0, append_only = 0
                      WHERE source_node_id = ?1 AND source_epoch = ?2 AND stream = ?3
                        AND block_index = ?4 AND digest_version = 3 AND length(digest) = 33",
                    params![source_node_id, source_epoch_i64, stream, block_index_i64],
                )
                .map_err(sqlite_error)?;
            transaction.commit().map_err(sqlite_error)?;
            return Ok(());
        }
        if record_count == 0 {
            transaction
                .execute(
                    "DELETE FROM repository_history_sequence_summary_blocks
                      WHERE source_node_id = ?1 AND source_epoch = ?2 AND stream = ?3
                        AND block_index = ?4",
                    params![source_node_id, source_epoch_i64, stream, block_index_i64],
                )
                .map_err(sqlite_error)?;
        } else {
            transaction
                .execute(
                    "INSERT INTO repository_history_sequence_summary_blocks
                       (source_node_id, source_epoch, stream, block_index, first_sequence,
                        last_sequence, record_count, digest, dirty, append_only, digest_version)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 0, 3)
                     ON CONFLICT(source_node_id, source_epoch, stream, block_index)
                     DO UPDATE SET first_sequence = excluded.first_sequence,
                       last_sequence = excluded.last_sequence, record_count = excluded.record_count,
                       digest = excluded.digest, dirty = 0, append_only = 0, digest_version = 3",
                    params![
                        source_node_id,
                        source_epoch_i64,
                        stream,
                        block_index_i64,
                        durable_i64(first_sequence.unwrap_or(first), "summary first")?,
                        durable_i64(last_sequence.unwrap_or(last), "summary last")?,
                        i64::try_from(record_count).unwrap_or(i64::MAX),
                        std::iter::once(3).chain(root).collect::<Vec<u8>>(),
                    ],
                )
                .map_err(sqlite_error)?;
        }
        transaction.commit().map_err(sqlite_error)
    }

    #[cfg(test)]
    pub(crate) fn repository_history_sequence_summary_blocks(
        &self,
    ) -> Result<Vec<RepositoryHistorySequenceSummaryBlock>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare(
                "SELECT source_node_id, source_epoch, stream, block_index, first_sequence,
                        last_sequence, record_count, digest
                   FROM repository_history_sequence_summary_blocks
                  WHERE dirty = 0 AND digest_version = 3 AND length(digest) = 33
                  ORDER BY source_node_id, source_epoch, stream, block_index",
            )
            .map_err(sqlite_error)?;
        statement
            .query_map([], |row| {
                let digest = row.get::<_, Vec<u8>>(7)?;
                let digest: [u8; 32] = digest
                    .strip_prefix(&[3])
                    .unwrap_or(&[])
                    .try_into()
                    .map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            7,
                            rusqlite::types::Type::Blob,
                            "summary digest must have the v3 format prefix".into(),
                        )
                    })?;
                Ok(RepositoryHistorySequenceSummaryBlock {
                    source_node_id: row.get(0)?,
                    source_epoch: checked_u64(row.get::<_, i64>(1)?, 1)?,
                    stream: row.get(2)?,
                    block_index: checked_u64(row.get::<_, i64>(3)?, 3)?,
                    first_sequence: checked_u64(row.get::<_, i64>(4)?, 4)?,
                    last_sequence: checked_u64(row.get::<_, i64>(5)?, 5)?,
                    record_count: checked_u64(row.get::<_, i64>(6)?, 6)?,
                    digest,
                })
            })
            .map_err(sqlite_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sqlite_error)
    }

    pub(crate) fn repository_history_sequence_summary_blocks_bounded(
        &self,
        limit: usize,
    ) -> Result<(Vec<RepositoryHistorySequenceSummaryBlock>, bool)> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok((Vec::new(), true));
        };
        let mut statement = connection
            .prepare(
                "SELECT source_node_id, source_epoch, stream, block_index, first_sequence,
                        last_sequence, record_count, digest
                   FROM repository_history_sequence_summary_blocks
                  WHERE dirty = 0 AND digest_version = 3 AND length(digest) = 33
                  ORDER BY source_node_id, source_epoch, stream, block_index
                  LIMIT ?1",
            )
            .map_err(sqlite_error)?;
        let rows = statement
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                let digest = row.get::<_, Vec<u8>>(7)?;
                let digest: [u8; 32] = digest
                    .strip_prefix(&[3])
                    .unwrap_or(&[])
                    .try_into()
                    .map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            7,
                            rusqlite::types::Type::Blob,
                            "summary digest must have the v3 format prefix".into(),
                        )
                    })?;
                Ok(RepositoryHistorySequenceSummaryBlock {
                    source_node_id: row.get(0)?,
                    source_epoch: checked_u64(row.get::<_, i64>(1)?, 1)?,
                    stream: row.get(2)?,
                    block_index: checked_u64(row.get::<_, i64>(3)?, 3)?,
                    first_sequence: checked_u64(row.get::<_, i64>(4)?, 4)?,
                    last_sequence: checked_u64(row.get::<_, i64>(5)?, 5)?,
                    record_count: checked_u64(row.get::<_, i64>(6)?, 6)?,
                    digest,
                })
            })
            .map_err(sqlite_error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(sqlite_error)?;
        let complete = rows.len() < limit;
        Ok((rows, complete))
    }
    /// Return one bounded keyset page for the persisted partition-summary rebuild. This is a
    /// maintenance path: callers may decode the payloads outside the HTTP summary request.
    pub(crate) fn repository_history_records_for_partition_summary(
        &self,
        after: Option<&RepositoryHistoryCompactionCursor>,
        limit: usize,
    ) -> Result<Vec<RepositoryHistoryRecordRow>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(Vec::new());
        };
        let after = after.cloned().unwrap_or(RepositoryHistoryCompactionCursor {
            observed_start_unix_seconds: 0,
            source_node_id: String::new(),
            source_epoch: 0,
            stream: String::new(),
            sequence: 0,
        });
        let after_source_epoch = durable_i64(after.source_epoch, "summary cursor source epoch")?;
        let after_sequence = durable_i64(after.sequence, "summary cursor sequence")?;
        let mut statement = connection
            .prepare(
                "
                SELECT source_node_id, source_epoch, stream, sequence, subject_node_id,
                       observer_node_id, schema_id, schema_version, record_key, is_tombstone,
                       observed_start, observed_end, received_at, payload
                FROM repository_history_records INDEXED BY repository_history_records_keyset
                WHERE is_tombstone = 0
                  AND (observed_start, source_node_id, source_epoch, stream, sequence)
                      > (?1, ?2, ?3, ?4, ?5)
                ORDER BY observed_start, source_node_id, source_epoch, stream, sequence
                LIMIT ?6
                ",
            )
            .map_err(sqlite_error)?;
        let mapped_rows = statement
            .query_map(
                params![
                    i64::try_from(after.observed_start_unix_seconds).unwrap_or(i64::MAX),
                    after.source_node_id,
                    after_source_epoch,
                    after.stream,
                    after_sequence,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                ],
                repository_history_record_row,
            )
            .map_err(sqlite_error)?;
        let mut rows = Vec::new();
        let mut payload_bytes = 0usize;
        for row in mapped_rows {
            let row = row.map_err(sqlite_error)?;
            let next_payload_bytes = payload_bytes.saturating_add(row.payload.len());
            if !rows.is_empty() && next_payload_bytes > 1024 * 1024 {
                break;
            }
            payload_bytes = next_payload_bytes;
            rows.push(row);
            if rows.len() >= limit {
                break;
            }
        }
        Ok(rows)
    }
}

fn checked_u64(value: i64, column: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            "summary integer must be nonnegative".into(),
        )
    })
}

fn hash_field(hasher: &mut sha2::Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

/// SQLite rows written by XP store a serialized `StoredRecord` in `payload`. That wrapper also
/// carries the local receive timestamp, which differs on each repository. Keep the wrapper
/// format for existing readers, but remove that replica-local field from v3 metadata. Legacy
/// tests and predecessor rows may contain arbitrary payload bytes, so only normalize a payload
/// that has the expected record identity; all other bytes retain their existing hash behavior.
fn canonical_sequence_summary_payload(
    payload: &[u8],
    source_node_id: &str,
    source_epoch: u64,
    stream: &str,
    sequence: u64,
) -> Vec<u8> {
    // The wrapper contains a large nested payload (tens to hundreds of KiB for runtime rows).
    // Parse only the top-level keys and keep every nested value as raw JSON: the previous
    // `Value` path rebuilt the whole tree, which dominated rebuild CPU. A `BTreeMap` still
    // sorts the keys, and raw values preserve the exact bytes produced by the writer, so the
    // canonical output is byte-identical to the predecessor implementation.
    let Ok(mut object) = serde_json::from_slice::<
        std::collections::BTreeMap<&str, &serde_json::value::RawValue>,
    >(payload) else {
        return payload.to_vec();
    };
    let identity_matches = object
        .get("source_node_id")
        .is_some_and(|value| raw_json_str_eq(value, source_node_id))
        && object
            .get("source_epoch")
            .and_then(|value| raw_json_u64(value))
            == Some(source_epoch)
        && object
            .get("stream")
            .is_some_and(|value| raw_json_str_eq(value, stream))
        && object.get("sequence").and_then(|value| raw_json_u64(value)) == Some(sequence)
        && object.contains_key("received_at_unix_seconds")
        && object.contains_key("payload");
    if !identity_matches {
        return payload.to_vec();
    }
    object.remove("received_at_unix_seconds");
    serde_json::to_vec(&object).unwrap_or_else(|_| payload.to_vec())
}

fn raw_json_str_eq(value: &serde_json::value::RawValue, expected: &str) -> bool {
    match serde_json::from_str::<&str>(value.get()) {
        Ok(borrowed) => borrowed == expected,
        Err(_) => serde_json::from_str::<String>(value.get()).is_ok_and(|owned| owned == expected),
    }
}

fn raw_json_u64(value: &serde_json::value::RawValue) -> Option<u64> {
    serde_json::from_str::<u64>(value.get()).ok()
}

fn hash_optional_u64(hasher: &mut sha2::Sha256, value: Option<u64>) {
    match value {
        Some(value) => {
            hasher.update([1]);
            hasher.update(value.to_be_bytes());
        }
        None => hasher.update([0]),
    }
}

fn hash_optional_bool(hasher: &mut sha2::Sha256, value: Option<bool>) {
    match value {
        Some(value) => hasher.update([if value { 2 } else { 1 }]),
        None => hasher.update([0]),
    }
}

fn checked_u32(value: i64, column: usize) -> rusqlite::Result<u32> {
    u32::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            "summary integer is out of range".into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical_value_path(
        payload: &[u8],
        source_node_id: &str,
        source_epoch: u64,
        stream: &str,
        sequence: u64,
    ) -> Vec<u8> {
        let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return payload.to_vec();
        };
        let Some(object) = value.as_object_mut() else {
            return payload.to_vec();
        };
        let identity_matches = object
            .get("source_node_id")
            .and_then(serde_json::Value::as_str)
            == Some(source_node_id)
            && object
                .get("source_epoch")
                .and_then(serde_json::Value::as_u64)
                == Some(source_epoch)
            && object.get("stream").and_then(serde_json::Value::as_str) == Some(stream)
            && object.get("sequence").and_then(serde_json::Value::as_u64) == Some(sequence)
            && object.contains_key("received_at_unix_seconds")
            && object.contains_key("payload");
        if !identity_matches {
            return payload.to_vec();
        }
        object.remove("received_at_unix_seconds");
        serde_json::to_vec(&value).unwrap_or_else(|_| payload.to_vec())
    }

    fn wrapper(extra: &str) -> Vec<u8> {
        format!(
            "{{\"observed_at_unix_seconds\":10,\"received_at_unix_seconds\":11,\
             \"source_node_id\":\"source\",\"source_epoch\":1,\"stream\":\"runtime\",\
             \"sequence\":1,\"subject_node_id\":\"subject\",\"observer_node_id\":\"observer\",\
             \"schema_id\":\"schema.v1\",\"schema_version\":1,\"record_key\":[107,101,121],\
             \"payload\":[1,2,3,4,5,6,7,8,9,10],\"tombstone\":false{}}}",
            extra
        )
        .into_bytes()
    }

    #[test]
    fn canonical_payload_fast_path_is_byte_identical_to_value_path() {
        let cases = vec![
            wrapper(""),
            wrapper(",\"extra\":[2,1]"),
            concat!(
                r#"{"source_node_id":"source","source_node_id":"source","#,
                r#""source_epoch":1,"stream":"runtime","sequence":1,"#,
                r#""received_at_unix_seconds":11,"payload":[1,2,3]}"#,
            )
            .as_bytes()
            .to_vec(),
        ];
        for payload in cases {
            assert_eq!(
                canonical_sequence_summary_payload(&payload, "source", 1, "runtime", 1),
                canonical_value_path(&payload, "source", 1, "runtime", 1)
            );
        }
        let escaped = concat!(
            r#"{"observed_at_unix_seconds":10,"received_at_unix_seconds":11,"#,
            r#""source_node_id":"sour\"ce","source_epoch":1,"#,
            r#""stream":"run\\time","sequence":1,"subject_node_id":"subject","#,
            r#""observer_node_id":"observer","schema_id":"schema.v1","#,
            r#""schema_version":1,"record_key":[107,101,121],"payload":[1,2,3],"#,
            r#""tombstone":false}"#,
        )
        .as_bytes();
        assert_eq!(
            canonical_sequence_summary_payload(escaped, "sour\"ce", 1, "run\\time", 1),
            canonical_value_path(escaped, "sour\"ce", 1, "run\\time", 1)
        );
    }

    #[test]
    fn canonical_payload_fast_path_retains_non_matching_bytes() {
        let cases = vec![
            b"not json".to_vec(),
            b"[1,2,3]".to_vec(),
            wrapper("")
                .into_iter()
                .map(|byte| if byte == b'1' { b'2' } else { byte })
                .collect(),
        ];
        for payload in cases {
            assert_eq!(
                canonical_sequence_summary_payload(&payload, "source", 99, "runtime", 1),
                canonical_value_path(&payload, "source", 99, "runtime", 1)
            );
        }
    }
}
