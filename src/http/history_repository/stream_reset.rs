use super::*;
use crate::state::history_repository::replica::is_resettable_source_stream;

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
            .map_err(repository_error)?;
    let Some(expected) = expected else {
        return Ok(Json(serde_json::json!({
            "preview": preview,
            "applied": false,
        })));
    };
    let applied = worker::repository_blocking(|| {
        runtime.apply_local_source_stream_reset(&request.stream, expected)
    })
    .map_err(repository_error)?;
    Ok(Json(serde_json::json!({
        "preview": applied,
        "applied": true,
    })))
}

#[cfg(test)]
#[path = "stream_reset_tests.rs"]
mod tests;
