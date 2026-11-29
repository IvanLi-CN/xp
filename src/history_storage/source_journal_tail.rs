use std::collections::BTreeMap;

use super::*;

impl HistoryStorage {
    /// `excluded_streams` are terminal streams whose durable rows must not keep asking for a
    /// hydration that will never load them.
    pub(crate) fn source_delivery_journal_has_unloaded_tail(
        &self,
        pending_by_stream: &BTreeMap<String, usize>,
        excluded_streams: &[String],
    ) -> Result<bool> {
        let mut backend = self.lock_backend();
        let Some(connection) = sqlite_connection(&mut backend)? else {
            return Ok(false);
        };
        let mut statement = connection
            .prepare(
                "SELECT stream, pending_segments
                 FROM source_delivery_journal_stream_state
                 WHERE pending_segments > 0",
            )
            .map_err(sqlite_error)?;
        let durable_by_stream = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(sqlite_error)?
            .collect::<std::result::Result<BTreeMap<_, _>, _>>()
            .map_err(sqlite_error)?;
        Ok(durable_by_stream
            .into_iter()
            .filter(|(stream, _)| !excluded_streams.iter().any(|excluded| excluded == stream))
            .any(|(stream, durable_count)| {
                let loaded_count = pending_by_stream.get(&stream).copied().unwrap_or_default();
                i64::try_from(loaded_count)
                    .map(|loaded_count| durable_count > loaded_count)
                    .unwrap_or(true)
            }))
    }
}
