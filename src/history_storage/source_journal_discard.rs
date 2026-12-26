use super::*;

impl HistoryStorage {
    /// Durable usage of one source stream, split from the whole-journal singleton counters.
    pub(crate) fn source_delivery_journal_stream_usage(
        &self,
        stream: &str,
        below_source_epoch: u64,
    ) -> Result<(usize, u64)> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok((0, 0));
        };
        let epoch = durable_i64(below_source_epoch, "journal stream reset epoch")?;
        connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(wire)), 0)
                 FROM source_delivery_journal
                 WHERE stream = ?1 AND source_epoch < ?2",
                params![stream, epoch],
                |row| {
                    let segments = row.get::<_, i64>(0)?;
                    let bytes = row.get::<_, i64>(1)?;
                    Ok((
                        usize::try_from(segments).unwrap_or(usize::MAX),
                        u64::try_from(bytes).unwrap_or_default(),
                    ))
                },
            )
            .map_err(sqlite_error)
    }

    /// Whole-journal usage that a collector quarantine does not own. Quarantined rows can only
    /// leave through an explicit reset, so they must not suspend capture for every other stream.
    pub(crate) fn source_delivery_journal_usage_excluding(
        &self,
        excluded_streams: &[String],
    ) -> Result<(usize, u64)> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok((0, 0));
        };
        let exclusion = excluded_stream_clause(excluded_streams, 1);
        connection
            .query_row(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(length(wire)), 0)
                     FROM source_delivery_journal
                     WHERE 1 = 1 {exclusion}"
                ),
                rusqlite::params_from_iter(
                    excluded_streams
                        .iter()
                        .map(|stream| rusqlite::types::Value::Text(stream.clone())),
                ),
                |row| {
                    let segments = row.get::<_, i64>(0)?;
                    let bytes = row.get::<_, i64>(1)?;
                    Ok((
                        usize::try_from(segments).unwrap_or(usize::MAX),
                        u64::try_from(bytes).unwrap_or_default(),
                    ))
                },
            )
            .map_err(sqlite_error)
    }

    /// Drop journal rows whose epoch is older than the minimum for their stream and optionally
    /// write the control snapshot in the same transaction. Returns the number of dropped rows.
    ///
    /// Adopting the epoch a collector named after a fork rejection abandons the previous chain.
    /// Those rows sort ahead of the fresh epoch in delivery order, so leaving them queued replays
    /// a rejected chain forever and holds the capacity guard shut.
    pub(crate) fn discard_source_delivery_journal_before_epochs(
        &self,
        stream_minimum_epochs: &[(String, u64)],
        control_payload: Option<&[u8]>,
    ) -> Result<usize> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Err(HistoryStorageError(
                "source delivery journal requires SQLite".to_owned(),
            ));
        };
        let transaction = connection.transaction().map_err(sqlite_error)?;
        let mut predicate_parts = Vec::with_capacity(stream_minimum_epochs.len());
        let mut bindings = Vec::with_capacity(stream_minimum_epochs.len() * 2);
        for (index, (stream, minimum_epoch)) in stream_minimum_epochs.iter().enumerate() {
            let stream_placeholder = index * 2 + 1;
            let epoch_placeholder = stream_placeholder + 1;
            predicate_parts.push(format!(
                "(stream = ?{stream_placeholder} AND source_epoch < ?{epoch_placeholder})"
            ));
            bindings.push(rusqlite::types::Value::Text(stream.clone()));
            bindings.push(rusqlite::types::Value::Integer(durable_i64(
                *minimum_epoch,
                "journal minimum source epoch",
            )?));
        }
        let predicate = predicate_parts.join(" OR ");
        let affected = if predicate.is_empty() {
            Vec::new()
        } else {
            let mut statement = transaction
                .prepare(&format!(
                    "SELECT stream, COUNT(*), COALESCE(SUM(length(wire)), 0)
                     FROM source_delivery_journal
                     WHERE {predicate}
                     GROUP BY stream"
                ))
                .map_err(sqlite_error)?;
            statement
                .query_map(rusqlite::params_from_iter(bindings.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(sqlite_error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sqlite_error)?
        };
        let total_segments: i64 = affected.iter().map(|(_, segments, _)| *segments).sum();
        let total_bytes: i64 = affected.iter().map(|(_, _, bytes)| *bytes).sum();
        if total_segments > 0 {
            transaction
                .execute(
                    &format!("DELETE FROM source_delivery_journal WHERE {predicate}"),
                    rusqlite::params_from_iter(bindings.iter()),
                )
                .map_err(sqlite_error)?;
            for (stream, segments, _) in &affected {
                transaction
                    .execute(
                        "UPDATE source_delivery_journal_stream_state
                         SET pending_segments = MAX(pending_segments - ?1, 0)
                         WHERE stream = ?2",
                        params![segments, stream],
                    )
                    .map_err(sqlite_error)?;
            }
            transaction
                .execute(
                    "DELETE FROM source_delivery_journal_stream_state
                     WHERE pending_segments <= 0",
                    [],
                )
                .map_err(sqlite_error)?;
            let replay_cursor = transaction
                .query_row(
                    "SELECT replay_stream_cursor
                     FROM source_delivery_journal_state
                     WHERE singleton = 1",
                    [],
                    |row| row.get::<_, Option<String>>(0),
                )
                .map_err(sqlite_error)?;
            let clear_replay_cursor = match replay_cursor.as_deref() {
                Some(stream) if affected.iter().any(|(name, _, _)| name == stream) => {
                    let remaining = transaction
                        .query_row(
                            "SELECT pending_segments
                             FROM source_delivery_journal_stream_state
                             WHERE stream = ?1",
                            [stream],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()
                        .map_err(sqlite_error)?;
                    remaining.unwrap_or(0) <= 0
                }
                _ => false,
            };
            transaction
                .execute(
                    "UPDATE source_delivery_journal_state
                     SET pending_segments = MAX(pending_segments - ?1, 0),
                         pending_bytes = MAX(pending_bytes - ?2, 0),
                         capacity_suspended = CASE
                           WHEN MAX(pending_segments - ?1, 0) * 100 < ?4
                             AND MAX(pending_bytes - ?2, 0) * 100 < ?5
                           THEN 0 ELSE capacity_suspended END,
                         replay_stream_cursor = CASE
                           WHEN ?3 != 0 THEN NULL ELSE replay_stream_cursor END
                     WHERE singleton = 1",
                    params![
                        total_segments,
                        total_bytes,
                        if clear_replay_cursor { 1_i64 } else { 0_i64 },
                        SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS as i64
                            * SOURCE_DELIVERY_JOURNAL_RESUME_PERCENT,
                        SOURCE_DELIVERY_JOURNAL_MAX_BYTES as i64
                            * SOURCE_DELIVERY_JOURNAL_RESUME_PERCENT,
                    ],
                )
                .map_err(sqlite_error)?;
        }
        if let Some(control_payload) = control_payload {
            write_snapshot(&transaction, REPOSITORY_REPLICA_KEY, control_payload)?;
        }
        transaction.commit().map_err(sqlite_error)?;
        finish_post_commit_maintenance(maintain_sqlite(connection));
        Ok(usize::try_from(total_segments).unwrap_or(usize::MAX))
    }

    /// Drop every undeliverable row for one abandoned source stream and write the new control
    /// snapshot in the same transaction. Only an operator-confirmed stream reset may call this.
    pub(crate) fn discard_source_delivery_journal_stream(
        &self,
        stream: &str,
        previous_source_epoch: u64,
        next_source_epoch: u64,
        expected_segments: usize,
        expected_bytes: u64,
        control_payload: &[u8],
    ) -> Result<()> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Err(HistoryStorageError(
                "source delivery journal requires SQLite".to_owned(),
            ));
        };
        if stream.is_empty() || previous_source_epoch >= next_source_epoch {
            return Err(HistoryStorageError(
                "source stream reset scope is invalid".to_owned(),
            ));
        }
        let transaction = connection.transaction().map_err(sqlite_error)?;
        let (segments, bytes) = transaction
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(wire)), 0)
                 FROM source_delivery_journal
                 WHERE stream = ?1 AND source_epoch < ?2",
                params![
                    stream,
                    durable_i64(next_source_epoch, "journal reset next epoch")?
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(sqlite_error)?;
        // The operator approved a preview that named these counts. If the journal moved between
        // that preview and this transaction, delete nothing and fail closed rather than discard a
        // different set of the only copy of those records.
        if usize::try_from(segments).unwrap_or(usize::MAX) != expected_segments
            || u64::try_from(bytes).unwrap_or_default() != expected_bytes
        {
            return Err(HistoryStorageError(STREAM_RESET_JOURNAL_CHANGED.to_owned()));
        }
        transaction
            .execute(
                "DELETE FROM source_delivery_journal
                 WHERE stream = ?1 AND source_epoch < ?2",
                params![
                    stream,
                    durable_i64(next_source_epoch, "journal reset next epoch")?
                ],
            )
            .map_err(sqlite_error)?;
        transaction
            .execute(
                "UPDATE source_delivery_journal_stream_state
                 SET pending_segments = (
                     SELECT COUNT(*) FROM source_delivery_journal WHERE stream = ?1
                 )
                 WHERE stream = ?1",
                [stream],
            )
            .map_err(sqlite_error)?;
        transaction
            .execute(
                "DELETE FROM source_delivery_journal_stream_state
                 WHERE stream = ?1 AND pending_segments <= 0",
                [stream],
            )
            .map_err(sqlite_error)?;
        if segments > 0 || bytes > 0 {
            transaction
                .execute(
                    "UPDATE source_delivery_journal_state
                     SET pending_segments = MAX(pending_segments - ?1, 0),
                         pending_bytes = MAX(pending_bytes - ?2, 0),
                         capacity_suspended = CASE
                           WHEN ((pending_segments - ?1) * 100 < ?4)
                             AND ((pending_bytes - ?2) * 100 < ?5)
                           THEN 0 ELSE capacity_suspended END,
                         replay_stream_cursor = CASE
                           WHEN replay_stream_cursor = ?3 THEN NULL ELSE replay_stream_cursor END
                     WHERE singleton = 1",
                    params![
                        segments,
                        bytes,
                        stream,
                        SOURCE_DELIVERY_JOURNAL_MAX_SEGMENTS as i64
                            * SOURCE_DELIVERY_JOURNAL_RESUME_PERCENT,
                        SOURCE_DELIVERY_JOURNAL_MAX_BYTES as i64
                            * SOURCE_DELIVERY_JOURNAL_RESUME_PERCENT,
                    ],
                )
                .map_err(sqlite_error)?;
        }
        write_snapshot(&transaction, REPOSITORY_REPLICA_KEY, control_payload)?;
        transaction.commit().map_err(sqlite_error)?;
        finish_post_commit_maintenance(maintain_sqlite(connection));
        Ok(())
    }
}

/// `AND stream NOT IN (...)` starting at the given one-based parameter index.
pub(super) fn excluded_stream_clause(streams: &[String], first_index: usize) -> String {
    if streams.is_empty() {
        return String::new();
    }
    let placeholders = (first_index..first_index + streams.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("AND stream NOT IN ({placeholders})")
}
