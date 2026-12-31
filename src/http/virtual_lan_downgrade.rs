use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    apply: bool,
    yes: bool,
}

pub(super) async fn prepare(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    ApiJson(request): ApiJson<Request>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let auth = internal
        .and_then(|Extension(auth)| auth.verified)
        .ok_or_else(|| ApiError::unauthorized("internal auth required"))?;
    if auth.context.sender_id != state.cluster.node_id {
        return Err(ApiError::unauthorized(
            "downgrade preparation requires local node identity",
        ));
    }
    if request.apply && !request.yes {
        return Err(ApiError::invalid_request(
            "downgrade preparation apply requires yes",
        ));
    }

    use crate::raft::virtual_lan_downgrade as downgrade;
    let data_dir = &state.config.data_dir;
    let residue = downgrade::inspect_async(data_dir)
        .await
        .map_err(downgrade_error)?;
    let (ready, live) = if request.apply && !residue.is_clear() {
        if residue.live {
            return Err(downgrade_not_ready(
                "remove Virtual LANs and peers before downgrading",
            ));
        }
        let raft = state
            .raft_rpc
            .as_ref()
            .ok_or_else(|| ApiError::internal("Raft unavailable"))?;
        downgrade::prepare(raft, data_dir, residue)
            .await
            .map_err(downgrade_error)?;
        (true, false)
    } else {
        (residue.is_clear(), residue.live)
    };
    Ok(Json(serde_json::json!({
        "ready": ready,
        "virtual_lan_desired_state_present": live
    })))
}

fn downgrade_not_ready(message: impl Into<String>) -> ApiError {
    ApiError::new(
        "virtual_lan_downgrade_not_ready",
        StatusCode::CONFLICT,
        message,
    )
}

fn downgrade_error(error: anyhow::Error) -> ApiError {
    downgrade_not_ready(format!("{error:#}"))
}
