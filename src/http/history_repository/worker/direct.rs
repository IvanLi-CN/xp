use axum::http::Method;
use serde::de::DeserializeOwned;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};
use tokio::sync::Semaphore;

use crate::{
    control_plane_mesh::{MeshPeerTarget, MeshRequest, PeerDirectPath},
    internal_auth::InternalRoute,
    state::history_repository::replica::RepositoryRuntimeError,
};

use super::super::MAX_REPOSITORY_DIRECT_RESPONSE_BYTES;
use super::{AppState, REPOSITORY_REQUEST_BUDGET};

const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
// Direct repair responses serialize bounded segment wires as JSON arrays, so allow envelope
// overhead while keeping the receiver's allocation finite.
const MAX_REPAIR_RESPONSE_BODY_BYTES: usize = MAX_REPOSITORY_DIRECT_RESPONSE_BYTES;
const REPAIR_RESPONSE_CHANGED_CODE: &str = "repository_repair_response_changed";
const REPAIR_RESPONSE_CHANGED_MESSAGE: &str =
    "repository repair response changed before completion";
const MAX_IN_FLIGHT_REPOSITORY_REQUESTS: usize = 4;

static REPOSITORY_REQUEST_LIMITERS: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn repository_request_limiter(peer_node_id: &str) -> Arc<Semaphore> {
    let mut limiters = match REPOSITORY_REQUEST_LIMITERS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    limiters
        .entry(peer_node_id.to_owned())
        .or_insert_with(|| Arc::new(Semaphore::new(MAX_IN_FLIGHT_REPOSITORY_REQUESTS)))
        .clone()
}

fn is_repair_response_changed_error(code: Option<&str>, message: &str) -> bool {
    code == Some(REPAIR_RESPONSE_CHANGED_CODE)
        || (code == Some("internal") && message == REPAIR_RESPONSE_CHANGED_MESSAGE)
}

fn is_source_sequence_rejection(status: u16, code: Option<&str>, detail: &str) -> bool {
    status == 400
        && code == Some("invalid_request")
        && (detail.starts_with("history sync protocol error: SequenceGap {")
            || detail == "history sync protocol error: HashChainMismatch")
}

/// Classify a `history_stream_quarantined` response. Without the structured identity the sender
/// cannot tell which stream is terminal, and treating the reply as a generic application rejection
/// would hand it to a path that considers application errors restartable, resuming the very retry
/// loop this classification exists to end.
fn stream_quarantined_error(
    parsed_error: Option<&serde_json::Value>,
    detail: &str,
) -> RepositoryDirectError {
    parsed_error
        .and_then(|error| error.get("details"))
        .and_then(|details| details.get("quarantine"))
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .map_or_else(
            || {
                RepositoryDirectError::Application(anyhow::anyhow!(
                    "repository peer quarantined a source stream without its identity: {detail}"
                ))
            },
            RepositoryDirectError::StreamQuarantined,
        )
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    truncate: bool,
) -> Result<Vec<u8>, RepositoryDirectError> {
    let mut body = Vec::with_capacity(max_bytes.min(16 * 1024));
    loop {
        if body.len() == max_bytes {
            if truncate {
                break;
            }
            if response
                .chunk()
                .await
                .map_err(|error| RepositoryDirectError::Transport(error.into()))?
                .is_some()
            {
                return Err(RepositoryDirectError::Application(anyhow::anyhow!(
                    "repository peer response body exceeds {max_bytes} bytes"
                )));
            }
            break;
        }
        let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| RepositoryDirectError::Transport(error.into()))?
        else {
            break;
        };
        let remaining = max_bytes - body.len();
        if chunk.len() > remaining {
            if truncate {
                body.extend_from_slice(&chunk[..remaining]);
                break;
            }
            return Err(RepositoryDirectError::Application(anyhow::anyhow!(
                "repository peer response body exceeds {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) async fn preserve_history_truncated(
    state: &AppState,
    history_truncated: bool,
) -> Result<(), RepositoryRuntimeError> {
    if history_truncated {
        super::repository_op(&state.repository_replica, |runtime| {
            runtime.mark_history_truncated()
        })
        .await?;
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum RepositoryDirectError {
    Transport(anyhow::Error),
    Application(anyhow::Error),
    SequenceRejected(anyhow::Error),
    StreamQuarantined(crate::history_sync::StreamQuarantine),
    Unsupported(anyhow::Error),
    RepairResponseChanged,
}

impl RepositoryDirectError {
    pub(in crate::http::history_repository) fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    pub(in crate::http::history_repository) fn is_repair_response_changed(&self) -> bool {
        matches!(self, Self::RepairResponseChanged)
    }
}

impl std::fmt::Display for RepositoryDirectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error)
            | Self::Application(error)
            | Self::SequenceRejected(error)
            | Self::Unsupported(error) => error.fmt(formatter),
            Self::StreamQuarantined(quarantine) => write!(
                formatter,
                "repository peer quarantined source stream {}/{} at epoch {} (watermark {})",
                quarantine.source_node_id,
                quarantine.stream,
                quarantine.quarantined_epoch,
                quarantine.receiver_watermark
            ),
            Self::RepairResponseChanged => REPAIR_RESPONSE_CHANGED_MESSAGE.fmt(formatter),
        }
    }
}

impl std::error::Error for RepositoryDirectError {}

pub(super) async fn clear_peer_deep_verification(
    state: &AppState,
    peer_repository_id: &str,
) -> anyhow::Result<()> {
    super::repository_op(&state.repository_replica, |runtime| {
        runtime.clear_direct_peer_deep_verification(peer_repository_id)
    })
    .await?;
    Ok(())
}

pub(crate) async fn repository_direct_request<T>(
    state: &AppState,
    peer: &MeshPeerTarget,
    method: Method,
    path_and_query: &str,
    body: Vec<u8>,
) -> Result<T, RepositoryDirectError>
where
    T: DeserializeOwned,
{
    let body = repository_direct_request_body(
        state,
        peer,
        method,
        path_and_query,
        body,
        MAX_REPAIR_RESPONSE_BODY_BYTES,
    )
    .await?;
    serde_json::from_slice(&body).map_err(|error| RepositoryDirectError::Application(error.into()))
}

pub(crate) async fn repository_read_only_direct_request<T>(
    state: &AppState,
    peer: &MeshPeerTarget,
    path: &str,
) -> Result<T, RepositoryDirectError>
where
    T: DeserializeOwned,
{
    let body = send_repository_request_on_path_body(
        state,
        peer,
        repository_direct_path(),
        Method::GET,
        path,
        Vec::new(),
        false,
        16 * 1024,
    )
    .await?;
    serde_json::from_slice(&body).map_err(|error| RepositoryDirectError::Application(error.into()))
}

pub(crate) async fn repository_direct_request_body(
    state: &AppState,
    peer: &MeshPeerTarget,
    method: Method,
    path_and_query: &str,
    body: Vec<u8>,
    max_success_body_bytes: usize,
) -> Result<Vec<u8>, RepositoryDirectError> {
    send_repository_request_on_path_body(
        state,
        peer,
        repository_direct_path(),
        method,
        path_and_query,
        body,
        true,
        max_success_body_bytes,
    )
    .await
}

fn repository_direct_path() -> PeerDirectPath {
    PeerDirectPath::ApiBaseUrl
}

#[allow(clippy::too_many_arguments)]
async fn send_repository_request_on_path_body(
    state: &AppState,
    peer: &MeshPeerTarget,
    path: PeerDirectPath,
    method: Method,
    path_and_query: &str,
    body: Vec<u8>,
    updates_active_path: bool,
    max_success_body_bytes: usize,
) -> Result<Vec<u8>, RepositoryDirectError> {
    let started = Instant::now();
    let limiter = repository_request_limiter(&peer.node_id);
    let _permit = tokio::time::timeout(REPOSITORY_REQUEST_BUDGET, limiter.acquire_owned())
        .await
        .map_err(|_| {
            RepositoryDirectError::Transport(anyhow::anyhow!("repository request queue timed out"))
        })?
        .map_err(|_| {
            RepositoryDirectError::Transport(anyhow::anyhow!(
                "repository request limiter is closed"
            ))
        })?;
    let remaining = REPOSITORY_REQUEST_BUDGET.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(RepositoryDirectError::Transport(anyhow::anyhow!(
            "repository request queue exhausted the request budget"
        )));
    }
    let request = MeshRequest {
        method,
        path_and_query: path_and_query.to_owned(),
        content_type: (!body.is_empty()).then(|| "application/json".to_owned()),
        body,
        total_budget: remaining,
        // History traffic is bound to the registered public HTTPS api_base_url. Ambiguous
        // transport outcomes fail closed instead of probing Mesh or Reverse Mesh.
        allow_ambiguous_fallback: false,
        request_id: crate::id::new_ulid_string(),
        route: InternalRoute::MeshV2,
        cluster_id: state.cluster.cluster_id.clone(),
        sender_id: state.cluster.node_id.clone(),
        updates_active_path,
    };
    let response = state
        .mesh_client
        .send_peer_direct_request(
            peer,
            path,
            request,
            state.cluster_ca_key_pem.as_deref().ok_or_else(|| {
                RepositoryDirectError::Transport(anyhow::anyhow!("cluster CA key is not available"))
            })?,
            &state.cluster_ca_pem,
        )
        .await
        .map_err(|error| RepositoryDirectError::Transport(error.into()))?;
    if !response.status().is_success() {
        let status = response.status();
        let remaining = REPOSITORY_REQUEST_BUDGET.saturating_sub(started.elapsed());
        let body = tokio::time::timeout(
            remaining,
            read_bounded_body(response, MAX_ERROR_BODY_BYTES, true),
        )
        .await
        .map_err(|_| {
            RepositoryDirectError::Transport(anyhow::anyhow!(
                "repository peer error response body timed out"
            ))
        })??;
        let parsed_error = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value.get("error").cloned());
        let code = parsed_error
            .as_ref()
            .and_then(|error| error.get("code"))
            .and_then(serde_json::Value::as_str);
        let detail = parsed_error
            .as_ref()
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        if is_repair_response_changed_error(code, &detail) {
            return Err(RepositoryDirectError::RepairResponseChanged);
        }
        if code == Some("history_stream_quarantined") {
            return Err(stream_quarantined_error(parsed_error.as_ref(), &detail));
        }
        if is_source_sequence_rejection(status.as_u16(), code, &detail) {
            return Err(RepositoryDirectError::SequenceRejected(anyhow::anyhow!(
                "repository peer rejected request with {status}: {detail}"
            )));
        }
        if path_and_query == "/api/admin/_internal/history-repository/sync-batch"
            && matches!(status.as_u16(), 404 | 405 | 501)
        {
            return Err(RepositoryDirectError::Unsupported(anyhow::anyhow!(
                "repository peer does not support sync batch with {status}: {detail}"
            )));
        }
        return Err(RepositoryDirectError::Application(anyhow::anyhow!(
            "repository peer rejected request with {status}: {detail}"
        )));
    }
    let remaining = REPOSITORY_REQUEST_BUDGET.saturating_sub(started.elapsed());
    let body = tokio::time::timeout(
        remaining,
        read_bounded_body(response, max_success_body_bytes, false),
    )
    .await
    .map_err(|_| {
        RepositoryDirectError::Transport(anyhow::anyhow!("repository peer response body timed out"))
    })??;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_IN_FLIGHT_REPOSITORY_REQUESTS, MAX_REPAIR_RESPONSE_BODY_BYTES,
        REPAIR_RESPONSE_CHANGED_CODE, REPAIR_RESPONSE_CHANGED_MESSAGE, RepositoryDirectError,
        is_repair_response_changed_error, read_bounded_body, repository_request_limiter,
        stream_quarantined_error,
    };
    use crate::control_plane_mesh::PeerDirectPath;
    use std::time::Duration;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[test]
    fn only_explicit_sequence_rejections_allow_stream_recovery() {
        for detail in [
            "history sync protocol error: SequenceGap { expected: 2262, actual: 2379 }",
            "history sync protocol error: HashChainMismatch",
        ] {
            assert!(super::is_source_sequence_rejection(
                400,
                Some("invalid_request"),
                detail
            ));
            for status in [401, 403, 409, 500, 503] {
                assert!(!super::is_source_sequence_rejection(
                    status,
                    Some("invalid_request"),
                    detail
                ));
            }
            assert!(!super::is_source_sequence_rejection(
                400,
                Some("internal"),
                detail
            ));
        }
        for detail in [
            "repository segment identity is not pinned for the authenticated sender",
            "repository segment encoding is invalid",
            "history storage failure",
        ] {
            assert!(!super::is_source_sequence_rejection(
                400,
                Some("invalid_request"),
                detail
            ));
        }
    }

    #[test]
    fn quarantine_error_keeps_the_stream_identity_and_fails_closed_without_it() {
        // The caller hands over the already-unwrapped `error` object.
        let identified = serde_json::json!({
            "code": "history_stream_quarantined",
            "details": {
                "quarantine": {
                    "source_node_id": "node-a",
                    "stream": "runtime",
                    "quarantined_epoch": 7,
                    "receiver_watermark": 2,
                    "next_epoch": 8,
                }
            }
        });
        match stream_quarantined_error(Some(&identified), "quarantined") {
            RepositoryDirectError::StreamQuarantined(quarantine) => {
                assert_eq!(quarantine.stream, "runtime");
                assert_eq!(quarantine.next_epoch, 8);
            }
            other => panic!("expected a structured quarantine, got {other:?}"),
        }

        // A peer that reports the code without the identity must not be mistaken for a restorable
        // application rejection.
        let unidentified = serde_json::json!({
            "code": "history_stream_quarantined",
            "message": "no identity"
        });
        match stream_quarantined_error(Some(&unidentified), "no identity") {
            RepositoryDirectError::Application(error) => {
                assert!(error.to_string().contains("without its identity"));
            }
            other => panic!("expected an explicit failure, got {other:?}"),
        }
    }

    #[test]
    fn repository_direct_path_is_public_even_when_mesh_is_configured() {
        assert_eq!(super::repository_direct_path(), PeerDirectPath::ApiBaseUrl);
    }

    #[test]
    fn repair_response_change_is_classified_from_peer_error() {
        let error = RepositoryDirectError::RepairResponseChanged;
        assert!(error.is_repair_response_changed());
        assert_eq!(error.to_string(), REPAIR_RESPONSE_CHANGED_MESSAGE);
    }

    #[test]
    fn old_internal_error_message_remains_compatible_with_new_error_code() {
        assert!(is_repair_response_changed_error(
            Some("internal"),
            REPAIR_RESPONSE_CHANGED_MESSAGE
        ));
        assert!(is_repair_response_changed_error(
            Some(REPAIR_RESPONSE_CHANGED_CODE),
            "different message"
        ));
        assert!(!is_repair_response_changed_error(
            Some("internal"),
            "different message"
        ));
    }

    #[tokio::test]
    async fn oversized_repair_response_body_is_rejected_before_decode() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![
                0;
                MAX_REPAIR_RESPONSE_BODY_BYTES
                    + 1
            ]))
            .mount(&server)
            .await;
        let response = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .expect("oversized response");
        let error = read_bounded_body(response, MAX_REPAIR_RESPONSE_BODY_BYTES, false)
            .await
            .expect_err("oversized body must be rejected");
        assert!(matches!(error, RepositoryDirectError::Application(_)));
    }

    #[tokio::test]
    async fn repair_response_body_at_limit_is_accepted() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![0; MAX_REPAIR_RESPONSE_BODY_BYTES]),
            )
            .mount(&server)
            .await;
        let response = reqwest::Client::new()
            .get(server.uri())
            .send()
            .await
            .expect("limit-sized response");
        let body = read_bounded_body(response, MAX_REPAIR_RESPONSE_BODY_BYTES, false)
            .await
            .expect("body at the limit must be accepted");
        assert_eq!(body.len(), MAX_REPAIR_RESPONSE_BODY_BYTES);
    }

    #[tokio::test]
    async fn repository_request_limiter_caps_in_flight_requests_per_peer() {
        let peer = format!("limiter-test-{}", crate::id::new_ulid_string());
        let limiter = repository_request_limiter(&peer);
        let mut permits = Vec::new();
        for _ in 0..MAX_IN_FLIGHT_REPOSITORY_REQUESTS {
            permits.push(limiter.clone().acquire_owned().await.unwrap());
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), limiter.clone().acquire_owned())
                .await
                .is_err()
        );
        drop(permits);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), limiter.acquire_owned())
                .await
                .expect("permit after release")
                .is_ok()
        );
    }
}
