use super::*;

use crate::state::history_storage::HistoryStorage;

impl HistoryStorage {
    /// Return the first pending row of each stream from the stream index, never scanning wire
    /// payloads for rows that will not be returned.
    pub(crate) fn source_delivery_journal_stream_heads(
        &self,
        streams: &[String],
        limit: usize,
        max_wire_bytes: usize,
    ) -> Result<Vec<SourceDeliveryJournalRow>> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(Vec::new());
        };
        if limit == 0 || max_wire_bytes == 0 {
            return Ok(Vec::new());
        }
        let transaction = connection.transaction().map_err(sqlite_error)?;
        let replay_cursor = transaction
            .query_row(
                "SELECT replay_stream_cursor
                 FROM source_delivery_journal_state
                 WHERE singleton = 1",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(sqlite_error)?;
        let mut live_streams = streams
            .iter()
            .filter(|stream| stream.as_str() != "tombstone")
            .cloned()
            .collect::<Vec<_>>();
        live_streams.sort();
        live_streams.dedup();
        let start = replay_cursor
            .as_deref()
            .and_then(|cursor| live_streams.iter().position(|stream| stream == cursor))
            .map_or(0, |index| (index + 1) % live_streams.len().max(1));
        let mut ordered_streams = Vec::with_capacity(live_streams.len() + 1);
        if streams.iter().any(|stream| stream == "tombstone") {
            ordered_streams.push("tombstone".to_owned());
        }
        ordered_streams.extend(
            (0..live_streams.len())
                .map(|offset| live_streams[(start + offset) % live_streams.len()].clone()),
        );

        let mut head_ids = Vec::with_capacity(ordered_streams.len().min(limit));
        let mut wire_bytes = 0_usize;
        for stream in ordered_streams.iter().take(limit) {
            let head = transaction
                .query_row(
                    "SELECT id, length(wire)
                     FROM source_delivery_journal
                     WHERE stream = ?1
                     ORDER BY source_node_id, source_epoch, first_sequence,
                              created_at, id
                     LIMIT 1",
                    [stream],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(sqlite_error)?;
            let Some((id, wire_len)) = head else {
                continue;
            };
            let wire_len = usize::try_from(wire_len)
                .map_err(|_| HistoryStorageError("negative journal wire length".to_owned()))?;
            if wire_len > max_wire_bytes.saturating_sub(wire_bytes) {
                continue;
            }
            wire_bytes = wire_bytes.saturating_add(wire_len);
            head_ids.push(id);
        }
        let mut heads = Vec::with_capacity(head_ids.len());
        for id in head_ids {
            heads.push(
                transaction
                    .query_row(
                        "SELECT id, stream, closed_at, identity, wire
                         FROM source_delivery_journal WHERE id = ?1",
                        [id],
                        source_delivery_journal_row,
                    )
                    .map_err(sqlite_error)?,
            );
        }
        transaction.commit().map_err(sqlite_error)?;
        Ok(heads)
    }
}
