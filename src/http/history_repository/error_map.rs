use super::*;

pub(crate) fn repository_error(error: RepositoryRuntimeError) -> ApiError {
    match error {
        RepositoryRuntimeError::Query(error) => ApiError::invalid_request(error.to_string()),
        RepositoryRuntimeError::WriteStopped(_) => {
            ApiError::conflict("repository history writes are temporarily stopped")
        }
        RepositoryRuntimeError::Protocol(error) => match error.stream_quarantine() {
            // A fork is terminal for that source stream. The sender needs the exact identity and
            // the epoch it must start next, and must not retry the same chain forever.
            Some(quarantine) => ApiError::new(
                "history_stream_quarantined",
                StatusCode::CONFLICT,
                "history source stream is quarantined after a fork",
            )
            .with_detail("quarantine", quarantine),
            None => ApiError::invalid_request(error.to_string()),
        },
        RepositoryRuntimeError::Replica(error) => ApiError::invalid_request(error.to_string()),
        RepositoryRuntimeError::ClusterBindingMismatch => {
            ApiError::unauthorized("repository cluster binding does not match")
        }
        RepositoryRuntimeError::LegacySegmentCursorIndexPending => {
            ApiError::conflict("repository segment cursor migration is in progress")
        }
        RepositoryRuntimeError::StateLimitExceeded => {
            ApiError::conflict("repository history capacity is exhausted")
        }
        RepositoryRuntimeError::RepairResponseChanged => ApiError::new(
            "repository_repair_response_changed",
            StatusCode::CONFLICT,
            "repository repair response changed before completion",
        ),
        RepositoryRuntimeError::SourceStreamNotQuarantined(stream) => ApiError::new(
            "history_stream_not_quarantined",
            StatusCode::CONFLICT,
            format!("source stream is not quarantined: {stream}"),
        ),
        RepositoryRuntimeError::SourceStreamResetFingerprintMismatch => ApiError::new(
            "history_stream_reset_fingerprint_mismatch",
            StatusCode::CONFLICT,
            "source stream reset fingerprint does not match the current state",
        ),
        RepositoryRuntimeError::SourceStreamResetJournalChanged => ApiError::new(
            "history_stream_reset_journal_changed",
            StatusCode::CONFLICT,
            "source stream reset journal changed since the preview; preview again",
        ),
        RepositoryRuntimeError::Storage(error) => ApiError::internal(error),
    }
}
