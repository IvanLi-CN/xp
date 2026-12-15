//! Read-only metrics scrape routes.
//!
//! Both endpoints accept only the cluster scrape credential. The admin token, a login JWT and an
//! internal signature never authenticate here, and an unconfigured node answers 404 instead of
//! falling back to another credential.

use super::*;
use crate::metrics_publication::ScrapeAuthOutcome;

pub(super) fn router() -> Router {
    Router::new()
        .route("/metrics", get(metrics_render))
        .route("/metrics/targets", get(metrics_targets))
}

async fn metrics_render(Extension(state): Extension<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize_scrape_request(&state, &headers).await {
        return response;
    }
    let snapshot = state.resource_monitoring.latest().await;
    let identity = crate::metrics_publication::RenderIdentity {
        cluster_id: &state.cluster.cluster_id,
        node_id: &state.cluster.node_id,
        version: crate::version::VERSION,
    };
    let body = crate::metrics_publication::render(snapshot.as_ref(), &identity);
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn metrics_targets(Extension(state): Extension<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize_scrape_request(&state, &headers).await {
        return response;
    }
    let groups = {
        let store = state.store.lock().await;
        crate::metrics_publication::scrape_targets(
            &store.list_nodes(),
            |node_id| store.get_node_capability_report(node_id),
            &state.cluster.cluster_id,
        )
    };
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(groups),
    )
        .into_response()
}

/// Authorize one scrape request, or answer the exact documented error.
async fn authorize_scrape_request(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = state.config.metrics_scrape_token_hash() else {
        // A disabled node must not reveal that the endpoint exists.
        return Err(ApiError::new(
            "metrics_publication_disabled",
            StatusCode::NOT_FOUND,
            "metrics publication is not configured",
        )
        .into_response());
    };
    let Some(token) = extract_bearer_token(headers) else {
        return Err(
            ApiError::unauthorized("missing or invalid authorization token").into_response(),
        );
    };
    match crate::metrics_publication::authorize_scrape(
        &expected,
        token,
        &state.admin_token_verifier,
    )
    .await
    {
        ScrapeAuthOutcome::Allowed => Ok(()),
        ScrapeAuthOutcome::Rejected => {
            Err(ApiError::unauthorized("missing or invalid authorization token").into_response())
        }
        ScrapeAuthOutcome::Busy => Err(ApiError::new(
            "metrics_auth_busy",
            StatusCode::SERVICE_UNAVAILABLE,
            "scrape credential verification is busy",
        )
        .into_response()),
    }
}
