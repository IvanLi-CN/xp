//! Read-only metrics scrape routes.
//!
//! Both endpoints accept only the cluster scrape credential. The admin token, a login JWT and an
//! internal signature never authenticate here, and an unconfigured node answers 404 instead of
//! falling back to another credential.

use super::*;
use crate::metrics_publication::ScrapeAuthOutcome;

const MAX_CAPTURE_GAP_EXPECTED_SLOTS_PER_MONITOR: usize = 1_000;
const CAPTURE_GAP_EXPECTED_SLOT_LOOKBACK_SECONDS: u64 = 90 * 60;

pub(super) fn router() -> Router {
    Router::new()
        .route("/metrics", get(metrics_render))
        .route("/metrics/endpoints", get(metrics_endpoints_render))
        .route("/metrics/monitors", get(metrics_monitors_render))
        .route("/metrics/targets", get(metrics_targets))
}

async fn metrics_render(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
    method: axum::http::Method,
) -> Response {
    if let Err(response) = authorize_scrape_request(&state, &headers).await {
        return response;
    }
    if method == axum::http::Method::HEAD {
        return prometheus_response(String::new());
    }
    let snapshot = state.resource_monitoring.latest().await;
    let local_node_id = state.cluster.node_id.clone();
    let node_rank = {
        let store = state.store.lock().await;
        let nodes = store.list_nodes();
        nodes
            .iter()
            .position(|node| node.node_id == local_node_id)
            .unwrap_or(0) as u64
            + 1
    };
    let runtime = state.node_runtime.snapshot(usize::MAX).await;
    let now = Utc::now();
    let traffic = state
        .node_history
        .node_traffic_report(&local_node_id, TrafficWindow::Hours24, now)
        .await;
    let mut body = crate::metrics_publication::render(snapshot.as_ref(), crate::version::VERSION);
    crate::metrics_publication::render_runtime_status(&mut body, &runtime);
    crate::metrics_publication::render_resource_alerts(
        &mut body,
        &state.resource_monitoring.alerts_cached().await,
    );
    let history_snapshot = state.node_history.snapshot(&local_node_id).await;
    let tcp_minute = crate::tcp_connection_history::local_latest_minute_cached(
        &state.config.data_dir,
        &local_node_id,
    )
    .await;
    crate::metrics_publication::render_tcp_connection_minute(&mut body, tcp_minute.as_ref());
    let (ip_samples, online_stats_unavailable) = {
        let store = state.store.lock().await;
        let usage = store.inbound_ip_usage();
        (
            usage.repository_samples_for_node(&local_node_id),
            usage.online_stats_unavailable,
        )
    };
    let rollups = state.resource_monitoring.recent_rollups(62).await;
    let (filtered_traffic, filtered_ip_samples, selected_rollups, overflow_flags) = state
        .metrics_replay
        .lock()
        .map(|mut replay| {
            let traffic = replay.take_new_traffic_buckets(
                history_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.traffic.as_ref()),
            );
            let ip_samples = replay.take_new_inbound_ip_samples(&ip_samples);
            let rollups = replay.take_new_resource_rollups(&rollups);
            let overflow = replay.take_overflow_flags();
            (traffic, ip_samples, rollups, overflow)
        })
        .unwrap_or_default();
    crate::metrics_publication::render_traffic_history(
        &mut body,
        filtered_traffic.as_ref(),
        history_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.sampling.as_ref()),
    );
    crate::metrics_publication::render_inbound_ip_history(
        &mut body,
        &filtered_ip_samples,
        online_stats_unavailable,
    );
    crate::metrics_publication::render_resource_rollups(&mut body, &selected_rollups);
    crate::metrics_publication::render_replay_overflow(
        &mut body,
        overflow_flags.0,
        overflow_flags.1,
        overflow_flags.2,
    );
    body.push_str(&crate::public_card_metrics::render(
        &runtime,
        node_rank,
        traffic.as_ref(),
        now,
    ));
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

async fn metrics_endpoints_render(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_scrape_request(&state, &headers).await {
        return response;
    }
    let local_node_id = state.cluster.node_id.clone();
    let points = {
        let store = state.store.lock().await;
        let mut points = Vec::new();
        for (endpoint_id, history) in &store.state().endpoint_probe_history {
            let sample = history
                .hours
                .iter()
                .rev()
                .find_map(|(_, hour)| hour.by_node.get(&local_node_id));
            let Some(sample) = sample else {
                continue;
            };
            let checked_at_unix_seconds = match DateTime::parse_from_rfc3339(&sample.checked_at) {
                Ok(value) => value.timestamp(),
                Err(error) => {
                    tracing::warn!(
                        endpoint_id = %endpoint_id,
                        %error,
                        "skipping endpoint probe sample with invalid checked_at"
                    );
                    continue;
                }
            };
            points.push(crate::metrics_publication::EndpointProbePoint {
                endpoint_id: endpoint_id.clone(),
                ok: sample.ok,
                skipped: sample.skipped,
                latency_ms: sample.latency_ms,
                checked_at_unix_seconds,
            });
        }
        points.sort_by(|left, right| left.endpoint_id.cmp(&right.endpoint_id));
        points
    };
    let mut body = String::new();
    crate::metrics_publication::render_endpoint_probe_metrics(&mut body, &points);
    prometheus_response(body)
}

async fn metrics_monitors_render(
    Extension(state): Extension<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_scrape_request(&state, &headers).await {
        return response;
    }
    let monitor_ids = {
        let store = state.store.lock().await;
        store
            .state()
            .service_monitors
            .values()
            .filter(|monitor| monitor.lifecycle != crate::uptime_monitor::MonitorLifecycle::Deleted)
            .map(|monitor| monitor.monitor_id.clone())
            .collect::<Vec<_>>()
    };
    let now = Utc::now().timestamp().max(0) as u64;
    let lookback_days = state.config.prometheus_query_max_window_days.clamp(1, 730);
    let lookback_start = now.saturating_sub(lookback_days.saturating_mul(86_400));
    let mut points = Vec::new();
    let mut capture_gap_slots = Vec::new();
    let mut capture_gap_truncated = Vec::new();
    for monitor_id in monitor_ids {
        match state.uptime.latest_scheduled(&monitor_id).await {
            Ok(Some(observation)) => {
                let result = match observation.outcome {
                    crate::uptime_monitor::ObservationOutcome::Success => "success",
                    crate::uptime_monitor::ObservationOutcome::Failure => "failure",
                    crate::uptime_monitor::ObservationOutcome::Unsupported => "unsupported",
                    crate::uptime_monitor::ObservationOutcome::Suspended => "suspended",
                };
                points.push(crate::metrics_publication::ServiceMonitorPoint {
                    monitor_id: monitor_id.clone(),
                    result: result.to_string(),
                    latency_ms: observation.latency_ms,
                    observed_at_unix_seconds: observation.observed_at_unix_seconds as i64,
                    slot_unix_seconds: observation.slot_unix_seconds as i64,
                    expected_observers: observation.expected_observer_count,
                });
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %monitor_id,
                    %error,
                    "failed to read latest scheduled service monitor observation"
                );
                capture_gap_truncated.push(monitor_id.clone());
            }
        }
        let gaps = match state
            .uptime
            .capture_gaps(&monitor_id, lookback_start, now, 10_001)
            .await
        {
            Ok(gaps) => gaps,
            Err(_) => {
                capture_gap_truncated.push(monitor_id.clone());
                continue;
            }
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut truncated = gaps.len() > 10_000;
        let expected_slot_floor = now.saturating_sub(CAPTURE_GAP_EXPECTED_SLOT_LOOKBACK_SECONDS);
        for gap in gaps {
            let interval = u64::from(gap.range.interval_seconds).max(60);
            let gap_start = gap.range.start_slot_unix_seconds.max(lookback_start);
            let end = gap.range.end_slot_unix_seconds.min(now);
            if end < expected_slot_floor {
                truncated = true;
                break;
            }
            let start = gap_start.max(expected_slot_floor);
            if gap_start < start {
                truncated = true;
            }
            if start > end {
                continue;
            }
            let mut slot = end;
            loop {
                if slot >= start {
                    if seen.len() >= MAX_CAPTURE_GAP_EXPECTED_SLOTS_PER_MONITOR {
                        truncated = true;
                        break;
                    }
                    if seen.insert(slot) {
                        capture_gap_slots.push(
                            crate::metrics_publication::ServiceMonitorExpectedSlot {
                                monitor_id: monitor_id.clone(),
                                slot_unix_seconds: i64::try_from(slot).unwrap_or(i64::MAX),
                                expected_observers: gap.range.observer_count(),
                            },
                        );
                    }
                }
                if slot < start || slot < interval {
                    break;
                }
                slot -= interval;
                if slot < start {
                    break;
                }
            }
            if truncated {
                break;
            }
        }
        if truncated {
            capture_gap_truncated.push(monitor_id);
        }
    }
    points.sort_by(|left, right| left.monitor_id.cmp(&right.monitor_id));
    capture_gap_slots.sort_by(|left, right| {
        left.monitor_id
            .cmp(&right.monitor_id)
            .then_with(|| left.slot_unix_seconds.cmp(&right.slot_unix_seconds))
    });
    capture_gap_truncated.sort();
    capture_gap_truncated.dedup();
    let mut body = String::new();
    crate::metrics_publication::render_service_monitor_metrics_with_capture_gaps(
        &mut body,
        &points,
        &capture_gap_slots,
        &capture_gap_truncated,
    );
    prometheus_response(body)
}

fn prometheus_response(body: String) -> Response {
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

/// Authorize one scrape request, or answer the exact documented error.
async fn authorize_scrape_request(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = state.config.metrics_scrape_token_hash() else {
        // A disabled node answers 404 so the surface never looks configured, but the body still
        // names the reason: an operator has to tell "not configured" apart from "no such route".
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
