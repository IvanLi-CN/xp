use super::*;

pub(crate) fn routes() -> axum::Router {
    use axum::routing::post;
    axum::Router::new().route(
        "/_internal/history-repository/stream-reset",
        post(admin_internal_history_repository_stream_reset),
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RepositoryStreamResetRequest {
    stream: String,
    #[serde(default)]
    apply: bool,
    #[serde(default)]
    yes: bool,
    #[serde(default)]
    expected_fingerprint: Option<String>,
}

pub(crate) async fn admin_internal_history_repository_stream_reset(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    ApiJson(request): ApiJson<RepositoryStreamResetRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let verified = internal
        .and_then(|Extension(auth)| auth.verified)
        .ok_or_else(|| ApiError::unauthorized("internal auth required"))?;
    if verified.context.sender_id != state.cluster.node_id {
        return Err(ApiError::unauthorized(
            "source stream resets require the local node identity",
        ));
    }
    if request.apply && !request.yes {
        return Err(ApiError::invalid_request("stream reset apply requires yes"));
    }
    if !is_resettable_source_stream(&request.stream) {
        return Err(ApiError::invalid_request(
            "stream reset only accepts a live source stream name",
        ));
    }
    let expected = if request.apply {
        Some(request.expected_fingerprint.as_deref().ok_or_else(|| {
            ApiError::invalid_request("stream reset apply requires the previewed fingerprint")
        })?)
    } else {
        None
    };
    let mut runtime = state.repository_replica.lock().await;
    let preview =
        worker::repository_blocking(|| runtime.source_stream_reset_preview(&request.stream))
            .map_err(stream_reset_error)?;
    let Some(expected) = expected else {
        return Ok(Json(serde_json::json!({
            "preview": preview,
            "applied": false,
        })));
    };
    let applied = worker::repository_blocking(|| {
        runtime.apply_local_source_stream_reset(&request.stream, expected)
    })
    .map_err(stream_reset_error)?;
    Ok(Json(serde_json::json!({
        "preview": applied,
        "applied": true,
    })))
}

fn stream_reset_error(error: RepositoryRuntimeError) -> ApiError {
    if let RepositoryRuntimeError::Storage(message) = &error {
        if message.starts_with("source stream is not quarantined") {
            return ApiError::new(
                "history_stream_not_quarantined",
                StatusCode::CONFLICT,
                message.clone(),
            );
        }
        if message.starts_with("source stream reset fingerprint") {
            return ApiError::new(
                "history_stream_reset_fingerprint_mismatch",
                StatusCode::CONFLICT,
                message.clone(),
            );
        }
    }
    repository_error(error)
}

/// Resettable streams are the durable source streams plus the tombstone stream. Backfill streams
/// carry a separate handoff contract and must not be reset here.
fn is_resettable_source_stream(stream: &str) -> bool {
    const STREAMS: [&str; 8] = [
        "runtime",
        "path_health",
        "traffic",
        "connections",
        "ip_usage",
        "tombstone",
        crate::uptime_monitor::UPTIME_HISTORY_STREAM,
        crate::resource_monitoring::RESOURCE_HISTORY_STREAM,
    ];
    STREAMS.contains(&stream)
}

#[cfg(test)]
#[path = "stream_reset_tests.rs"]
mod tests;
