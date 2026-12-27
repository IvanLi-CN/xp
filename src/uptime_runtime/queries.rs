use rusqlite::OptionalExtension;

use super::{Observation, UptimeHandle};

impl UptimeHandle {
    pub async fn latest(&self, monitor_id: &str) -> Result<Option<Observation>, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        runtime
            .connection
            .query_row(
                "SELECT payload FROM uptime_observations
                 WHERE monitor_id = ?1 ORDER BY observed_at_unix_seconds DESC, id DESC LIMIT 1",
                [monitor_id],
                |row| {
                    let payload: Vec<u8> = row.get(0)?;
                    serde_json::from_slice(&payload).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Blob,
                            Box::new(error),
                        )
                    })
                },
            )
            .optional()
    }

    pub async fn latest_scheduled(
        &self,
        monitor_id: &str,
    ) -> Result<Option<Observation>, rusqlite::Error> {
        let runtime = self.inner.lock().await;
        runtime
            .connection
            .query_row(
                "SELECT payload FROM uptime_observations
                 WHERE monitor_id = ?1 AND ad_hoc = 0
                 ORDER BY observed_at_unix_seconds DESC, id DESC LIMIT 1",
                [monitor_id],
                |row| {
                    let payload: Vec<u8> = row.get(0)?;
                    serde_json::from_slice(&payload).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Blob,
                            Box::new(error),
                        )
                    })
                },
            )
            .optional()
    }
}
