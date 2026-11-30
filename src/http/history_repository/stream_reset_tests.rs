use super::*;
use crate::internal_auth::{InternalRoute, RequestContext, VerifiedRequest};
#[path = "worker/backfill/tests/app_state.rs"]
mod fixture;

fn auth(state: &AppState, sender: &str) -> Option<Extension<InternalSignatureAuth>> {
    Some(Extension(InternalSignatureAuth {
        verified: Some(VerifiedRequest {
            context: RequestContext::now(
                InternalRoute::MeshV2,
                state.cluster.cluster_id.clone(),
                sender,
                state.cluster.node_id.clone(),
                "stream-reset-test",
            ),
            body_sha256: String::new(),
            canonical_sha256: String::new(),
            idempotency_sha256: String::new(),
        }),
    }))
}

fn request(stream: &str) -> RepositoryStreamResetRequest {
    RepositoryStreamResetRequest {
        stream: stream.to_owned(),
        apply: true,
        yes: true,
        expected_fingerprint: None,
    }
}

#[tokio::test]
async fn stream_reset_requires_local_identity_and_an_explicit_fingerprint() {
    let directory = tempfile::tempdir().unwrap();
    let state = fixture::app_state(directory.path());

    for identity in [None, auth(&state, "another-member")] {
        let error = admin_internal_history_repository_stream_reset(
            Extension(state.clone()),
            identity,
            ApiJson(request("runtime")),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    let local = || auth(&state, &state.cluster.node_id);
    let mut unconfirmed = request("runtime");
    unconfirmed.yes = false;
    let error = admin_internal_history_repository_stream_reset(
        Extension(state.clone()),
        local(),
        ApiJson(unconfirmed),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);

    let error = admin_internal_history_repository_stream_reset(
        Extension(state.clone()),
        local(),
        ApiJson(request("runtime")),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.status,
        StatusCode::BAD_REQUEST,
        "apply without the previewed fingerprint must not discard the stream"
    );

    let error = admin_internal_history_repository_stream_reset(
        Extension(state.clone()),
        local(),
        ApiJson(request("runtime-backfill-node-b")),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.status,
        StatusCode::BAD_REQUEST,
        "backfill streams keep their own handoff contract"
    );

    let mut preview = request("runtime");
    preview.apply = false;
    let error = admin_internal_history_repository_stream_reset(
        Extension(state.clone()),
        local(),
        ApiJson(preview),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.status,
        StatusCode::CONFLICT,
        "a stream that is not quarantined has nothing to abandon"
    );
}
