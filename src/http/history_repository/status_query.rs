use super::*;
use crate::control_plane_mesh::MeshPeerTarget;

/// One monitor's status window for a batched repository read.
pub(crate) struct MonitorHistoryWindow<'a> {
    pub(crate) monitor_id: &'a str,
    pub(crate) start_unix_seconds: u64,
    pub(crate) end_unix_seconds: u64,
}

/// Answers many monitor status windows with one repository query-gate acquisition, one local
/// replica lock and one prepare step. A window whose local replica does not cover it falls back
/// to the same peer selection as a single query; failures degrade that window to `None` so a
/// status read can still use node-local observations.
pub(crate) async fn query_service_monitor_histories(
    state: &AppState,
    windows: &[MonitorHistoryWindow<'_>],
) -> Vec<Option<RepositoryHistoryQueryResponse>> {
    let mut results = vec![None; windows.len()];
    let requests = windows
        .iter()
        .map(monitor_history_request)
        .collect::<Vec<_>>();
    let queries = requests
        .iter()
        .map(|request| history_query_from_request(request).ok())
        .collect::<Vec<_>>();
    let valid = queries
        .iter()
        .enumerate()
        .filter_map(|(index, query)| query.clone().map(|query| (index, query)))
        .collect::<Vec<_>>();
    if valid.is_empty() {
        return results;
    }
    let now = u64::try_from(Utc::now().timestamp()).unwrap_or_default();
    let (ready_repository_ids, peers) = worker::ready_repository_peers(state)
        .await
        .unwrap_or_default();
    let local_is_ready = ready_repository_ids
        .iter()
        .any(|repository_id| repository_id == &state.cluster.node_id);
    let Ok(local_answers) = local_repository_queries(state, valid, now, local_is_ready).await
    else {
        return results;
    };
    let mut pending = Vec::new();
    for (index, answer) in local_answers {
        let Ok(local_response) = answer else {
            continue;
        };
        let Some(query) = queries[index].clone() else {
            continue;
        };
        if local_selection::local_repository_covers(
            state,
            &local_response,
            &requests[index],
            local_is_ready,
        ) {
            results[index] = Some(local_response);
        } else {
            pending.push((index, query, local_response));
        }
    }
    // Every uncovered window asks its peers concurrently, so a list read does not serialize one
    // full peer fan-out per monitor.
    let peers = peers.as_slice();
    let fallbacks = futures_util::future::join_all(pending.into_iter().map(
        |(index, query, local_response)| {
            let request = &requests[index];
            async move {
                let response =
                    select_peer_repository_response(state, &query, request, local_response, peers)
                        .await
                        .ok();
                (index, response)
            }
        },
    ))
    .await;
    for (index, response) in fallbacks {
        results[index] = response;
    }
    results
}

/// Builds the repository request for one monitor window: the subject is the monitor id and the
/// schema identifies the uptime stream family, matching the single-monitor query handler.
fn monitor_history_request(window: &MonitorHistoryWindow<'_>) -> RepositoryHistoryQuery {
    RepositoryHistoryQuery {
        start_unix_seconds: window.start_unix_seconds,
        end_unix_seconds: window.end_unix_seconds,
        page_size: 1_000,
        page_cursor: None,
        subject_node_id: Some(window.monitor_id.to_owned()),
        schema_id: Some(crate::uptime_monitor::UPTIME_HISTORY_SCHEMA.to_owned()),
    }
}

/// Runs every valid local replica query under one gate permit, one replica lock and one prepare
/// step, so a list read does not serialize a prepare step per monitor.
async fn local_repository_queries(
    state: &AppState,
    queries: Vec<(usize, HistoryQuery)>,
    now: u64,
    local_is_ready: bool,
) -> Result<
    Vec<(
        usize,
        Result<RepositoryHistoryQueryResponse, RepositoryRuntimeError>,
    )>,
    String,
> {
    let query_permit = state
        .repository_query_gate
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "repository query gate is closed".to_owned())?;
    let replica = state.repository_replica.clone();
    let node_id = state.cluster.node_id.clone();
    tokio::task::spawn_blocking(move || {
        let _query_permit = query_permit;
        let mut runtime = replica.blocking_lock();
        runtime
            .prepare_for_replication(now)
            .map_err(|error| error.to_string())?;
        let local = LocalQueryMetadata::current_window(now);
        Ok::<_, String>(
            queries
                .into_iter()
                .map(|(index, query)| {
                    let response = if local_is_ready {
                        runtime.query(&node_id, query.clone(), local.clone())
                    } else {
                        runtime.query_local_only(query, local.clone())
                    };
                    (index, response)
                })
                .collect(),
        )
    })
    .await
    .map_err(|error| format!("repository query task failed: {error}"))?
}

/// Selects the best response among the local replica and every ready peer for one request whose
/// local replica did not cover the window.
pub(crate) async fn select_peer_repository_response(
    state: &AppState,
    query: &HistoryQuery,
    request: &RepositoryHistoryQuery,
    local_response: RepositoryHistoryQueryResponse,
    peers: &[MeshPeerTarget],
) -> Result<RepositoryHistoryQueryResponse, ApiError> {
    let body =
        serde_json::to_vec(request).map_err(|error| ApiError::internal(error.to_string()))?;

    // Ask every ready peer at once. Serially awaiting up to 64 peers is what made this endpoint
    // swing between one and fourteen seconds: one slow peer added its full latency to the request.
    let peer_requests = futures_util::future::join_all(
        peers
            .iter()
            .filter(|peer| peer.node_id != state.cluster.node_id)
            .take(MAX_REPAIR_REQUEST_IDS)
            .map(|peer| {
                worker::repository_direct_request::<RepositoryHistoryQueryResponse>(
                    state,
                    peer,
                    axum::http::Method::POST,
                    "/api/admin/_internal/history-repository/query",
                    body.clone(),
                )
            }),
    )
    .await;
    let mut responses = vec![local_response];
    responses.extend(peer_requests.into_iter().flatten());
    let mut candidates = Vec::with_capacity(responses.len());
    for response in &responses {
        let plan = response.plan();
        let Some(coverage) = plan.coverage().cloned() else {
            continue;
        };
        let candidate = match plan.repository_id() {
            Some(repository_id) => QueryCandidate::ready(
                repository_id,
                coverage,
                plan.watermarks().iter().cloned(),
                plan.gaps().iter().cloned(),
                plan.clock_skew_seconds(),
            ),
            None => QueryCandidate::local(
                coverage,
                plan.watermarks().iter().cloned(),
                plan.gaps().iter().cloned(),
                plan.clock_skew_seconds(),
            ),
        }
        .map_err(|error| ApiError::internal(error.to_string()))?;
        candidates.push(candidate);
    }
    let selected = QuerySelector::select(query, candidates)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let response = match selected.repository_id() {
        Some(repository_id) => responses
            .into_iter()
            .find(|response| response.plan().repository_id() == Some(repository_id))
            .ok_or_else(|| ApiError::internal("selected repository response is unavailable"))?,
        None => responses
            .into_iter()
            .find(|response| response.plan().repository_id().is_none())
            .ok_or_else(|| ApiError::internal("local history response is unavailable"))?,
    };
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batched_monitor_requests_carry_the_monitor_subject_and_uptime_schema() {
        let monitor_id = xp_test_fixtures::identifier_ulid_a();
        let request = monitor_history_request(&MonitorHistoryWindow {
            monitor_id,
            start_unix_seconds: 100,
            end_unix_seconds: 200,
        });
        assert_eq!(request.subject_node_id.as_deref(), Some(monitor_id));
        assert_eq!(
            request.schema_id.as_deref(),
            Some(crate::uptime_monitor::UPTIME_HISTORY_SCHEMA)
        );
        assert_eq!(request.page_size, 1_000);
        assert_eq!(request.page_cursor, None);
    }

    #[test]
    fn monitor_history_query_keeps_page_cursor_subject_and_schema() {
        let mut request = monitor_history_request(&MonitorHistoryWindow {
            monitor_id: xp_test_fixtures::identifier_ulid_a(),
            start_unix_seconds: 100,
            end_unix_seconds: 200,
        });
        request.page_cursor = Some("10".to_owned());
        let query = history_query_from_request(&request).expect("valid monitor query");
        assert_eq!(query.page_offset().expect("page offset"), 10);
        assert_eq!(query.subject_node_id(), request.subject_node_id.as_deref());
        assert_eq!(query.schema_id(), request.schema_id.as_deref());
    }
}
