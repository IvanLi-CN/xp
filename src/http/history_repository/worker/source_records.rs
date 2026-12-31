use super::source::MAX_SOURCE_PAYLOAD_BYTES;
use super::*;

/// Resource history is a signed stream consumed by repositories that may still
/// predate the xp-proxy role. Only emit that role after every Raft member and every
/// ready history repository has reported support, so a rolling upgrade never sends
/// an undecodable metric key.
pub(super) async fn resource_xp_proxy_role_supported(state: &AppState) -> bool {
    let metrics = super::super::super::raft_metrics(state);
    let membership = metrics.membership_config.membership();
    let store = state.store.lock().await;
    let nodes_by_raft_id = store
        .list_nodes()
        .into_iter()
        .filter_map(|node| {
            crate::raft::types::raft_node_id_from_ulid(&node.node_id)
                .ok()
                .map(|raft_node_id| (raft_node_id, node.node_id))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let raft_node_ids = membership
        .nodes()
        .map(|(raft_node_id, _)| *raft_node_id)
        .collect::<Vec<_>>();
    if raft_node_ids
        .iter()
        .any(|raft_node_id| !nodes_by_raft_id.contains_key(raft_node_id))
    {
        return false;
    }
    let mut required_node_ids = raft_node_ids
        .iter()
        .filter_map(|raft_node_id| nodes_by_raft_id.get(raft_node_id).cloned())
        .collect::<Vec<_>>();
    if let Some(repository_membership) = store.state().repository_membership.as_ref() {
        required_node_ids.extend(
            repository_membership
                .ready_members()
                .map(|member| member.node_id().as_str().to_owned()),
        );
    }
    required_node_ids.sort();
    required_node_ids.dedup();
    let reports = required_node_ids
        .iter()
        .filter_map(|node_id| {
            store
                .get_node_capability_report(node_id)
                .map(|report| (node_id.clone(), report))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    all_xp_proxy_role_supported(&state.cluster.node_id, &required_node_ids, &reports)
}

fn all_xp_proxy_role_supported(
    local_node_id: &str,
    node_ids: &[String],
    reports: &std::collections::BTreeMap<String, crate::capability_evidence::NodeCapabilityReport>,
) -> bool {
    node_ids.iter().all(|node_id| {
        node_id == local_node_id || report_supports_xp_proxy_role(reports.get(node_id))
    })
}

/// A capability set is a build property, not a liveness signal. The self-report
/// worker only rewrites a report when the node's version or capabilities change,
/// so an old `reported_at` must not close the gate for a member that still runs
/// a supporting build.
fn report_supports_xp_proxy_role(
    report: Option<&crate::capability_evidence::NodeCapabilityReport>,
) -> bool {
    report.is_some_and(|report| {
        report.supports(crate::resource_monitoring::RESOURCE_XP_PROXY_ROLE_CAPABILITY)
    })
}

const MAX_SOURCE_SUMMARY_ITEMS: usize = 64;
pub(super) const MAX_PATH_HEALTH_SOURCE_PEERS: usize = 16;
pub(super) const MAX_PATH_HEALTH_SOURCE_BUCKETS_PER_PEER: usize = 1;

pub(super) async fn publish_local_history_segments(state: &AppState) -> anyhow::Result<()> {
    const MAX_PAGES_PER_CYCLE: usize = 16;
    // Initial peer imports are the only path that can close a historical source hole. The local
    // source journal is durable and capacity-bounded, so defer its replay while a current source
    // still needs its first import; this prevents two write-heavy paths from starving each other.
    if super::backfill::initial_history_source_backfill_pending(state).await {
        return Ok(());
    }
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or_default();
    let (ready_repository_ids, peers) = match super::ready_repository_peers(state).await {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(error = %error, "history source collection unavailable before replay");
            return Ok(());
        }
    };
    let available_ready_repository_ids =
        super::available_ready_repository_ids(&ready_repository_ids, &peers);
    let collector_repository_ids =
        source_collector_repository_ids(&available_ready_repository_ids, &peers);
    if collector_repository_ids.is_none() {
        // Persist one bounded capture page even when every Ready peer is missing metadata.
        // Delivery remains deferred until a usable collector appears on a later cycle.
        super::publish_local_history_segment(state, &ready_repository_ids, None, &peers, now, true)
            .await?;
        return Ok(());
    }
    let mut capture_live = true;
    for _ in 0..MAX_PAGES_PER_CYCLE {
        if !super::publish_local_history_segment(
            state,
            &ready_repository_ids,
            collector_repository_ids.as_deref(),
            &peers,
            now,
            capture_live,
        )
        .await?
        {
            break;
        }
        capture_live = false;
    }
    Ok(())
}

fn source_collector_repository_ids(
    ready_repository_ids: &[String],
    peers: &[MeshPeerTarget],
) -> Option<Vec<String>> {
    let available = ready_repository_ids
        .iter()
        .filter(|repository_id| peers.iter().any(|peer| &peer.node_id == *repository_id))
        .cloned()
        .collect::<Vec<_>>();
    (!available.is_empty()).then_some(available)
}

pub(super) struct SourceRecordBatch {
    records: Option<Vec<SyncRecord>>,
    pub(super) deletion_markers: Vec<crate::node_history::RepositoryHistoryDeletionMarker>,
    pub(super) deletion_snapshot_version: Option<u64>,
    pub(super) uptime_observation_ids: Vec<String>,
    pub(super) uptime_capture_gap_ids: Vec<String>,
    pub(super) resource_rollup_buckets: Vec<i64>,
    pub(super) resource_gap_ids: Vec<i64>,
    pub(super) tcp_connection_daily_buckets: Vec<i64>,
}

impl SourceRecordBatch {
    pub(super) fn empty() -> Self {
        Self {
            records: Some(Vec::new()),
            deletion_markers: Vec::new(),
            deletion_snapshot_version: None,
            uptime_observation_ids: Vec::new(),
            uptime_capture_gap_ids: Vec::new(),
            resource_rollup_buckets: Vec::new(),
            resource_gap_ids: Vec::new(),
            tcp_connection_daily_buckets: Vec::new(),
        }
    }

    pub(super) fn has_records(&self) -> bool {
        self.records
            .as_ref()
            .is_some_and(|records| !records.is_empty())
    }

    pub(super) fn take_records(&mut self) -> Vec<SyncRecord> {
        self.records.take().unwrap_or_default()
    }

    pub(super) async fn mark_uptime_observations_enqueued(
        &self,
        state: &AppState,
    ) -> anyhow::Result<()> {
        state
            .uptime
            .mark_enqueued(&self.uptime_observation_ids)
            .await?;
        state
            .uptime
            .mark_capture_gaps_enqueued(&self.uptime_capture_gap_ids)
            .await?;
        Ok(())
    }

    pub(super) async fn release_uptime_capture_gaps(&self, state: &AppState) -> anyhow::Result<()> {
        state
            .uptime
            .release_capture_gaps(&self.uptime_capture_gap_ids)
            .await?;
        Ok(())
    }

    pub(super) async fn mark_resources_enqueued(&self, state: &AppState) {
        state
            .resource_monitoring
            .mark_rollups_enqueued(&self.resource_rollup_buckets)
            .await;
        state
            .resource_monitoring
            .mark_gaps_enqueued(&self.resource_gap_ids)
            .await;
        if !self.tcp_connection_daily_buckets.is_empty() {
            let data_dir = state.config.data_dir.clone();
            let node_id = state.cluster.node_id.clone();
            let buckets = self.tcp_connection_daily_buckets.clone();
            match tokio::task::spawn_blocking(move || {
                crate::tcp_connection_history::mark_daily_payloads_delivered(
                    &data_dir, &node_id, &buckets,
                )
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(%err, "failed to mark tcp connection daily buckets delivered");
                }
                Err(err) => {
                    tracing::warn!(%err, "tcp connection daily delivery task failed");
                }
            }
        }
    }
}

pub(super) async fn source_records(
    state: &AppState,
    now: u64,
    quarantined_streams: &std::collections::BTreeSet<String>,
) -> anyhow::Result<SourceRecordBatch> {
    let runtime = state.node_runtime.snapshot(50).await;
    let history = state.node_history.snapshot(&state.cluster.node_id).await;
    let mesh = state
        .mesh_telemetry
        .history_source_snapshot(
            MAX_PATH_HEALTH_SOURCE_PEERS,
            MAX_PATH_HEALTH_SOURCE_BUCKETS_PER_PEER,
            MAX_SOURCE_PAYLOAD_BYTES,
        )
        .await;
    let (deletion_snapshot_version, deletion_markers) = state
        .node_history
        .repository_deletion_capture_page(&state.cluster.node_id, &state.cluster.cluster_id)
        .await?;
    // A quarantined producer stream keeps its pending rows in the local buffer: they are the only
    // copy, and marking them enqueued would delete the evidence the reset is supposed to abandon.
    let uptime_quarantined =
        quarantined_streams.contains(crate::uptime_monitor::UPTIME_HISTORY_STREAM);
    let resource_quarantined =
        quarantined_streams.contains(crate::resource_monitoring::RESOURCE_HISTORY_STREAM);
    let pending_uptime_observations = if uptime_quarantined {
        Vec::new()
    } else {
        state.uptime.pending(512).await?
    };
    let pending_resource_rollups = if resource_quarantined {
        Vec::new()
    } else {
        state.resource_monitoring.pending_rollups(64).await
    };
    let pending_resource_gaps = if resource_quarantined {
        Vec::new()
    } else {
        state.resource_monitoring.pending_gaps(64).await
    };
    let (inbound_ip, connections) = {
        let store = state.store.lock().await;
        let inbound_ip = serde_json::json!({
            "generated_at": store.inbound_ip_usage().generated_at,
            "latest_minute": store.inbound_ip_usage().latest_minute,
            "online_stats_unavailable": store.inbound_ip_usage().online_stats_unavailable,
            "memberships": store.inbound_ip_usage().memberships.values()
                .filter(|membership| membership.node_id == state.cluster.node_id)
                .take(MAX_SOURCE_SUMMARY_ITEMS)
                .map(|membership| serde_json::json!({
                    "user_id": membership.user_id,
                    "endpoint_id": membership.endpoint_id,
                    "endpoint_tag": membership.endpoint_tag,
                    "ip_count": membership.ips.len(),
                    "last_seen_at": membership.ips.values()
                        .map(|record| record.last_seen_at.as_str())
                        .max(),
                }))
                .collect::<Vec<_>>(),
        });
        let connections = serde_json::json!({
            "generated_at": store.tcp_connection_usage().generated_at,
            "latest_minute": store.tcp_connection_usage().latest_minute,
            "linux_only": store.tcp_connection_usage().linux_only,
            "endpoints": store.tcp_connection_usage().endpoints.values()
                .filter(|endpoint| endpoint.node_id == state.cluster.node_id)
                .take(MAX_SOURCE_SUMMARY_ITEMS)
                .map(|endpoint| serde_json::json!({
                    "endpoint_id": endpoint.endpoint_id,
                    "endpoint_tag": endpoint.endpoint_tag,
                    "port": endpoint.port,
                    "count": endpoint.counts.last().copied().unwrap_or_default(),
                }))
                .collect::<Vec<_>>(),
        });
        (inbound_ip, connections)
    };
    let traffic = history.as_ref().map(|history| {
        serde_json::json!({
            "last_synced_at": history.last_synced_at,
            "last_sync_error": history.last_sync_error,
            "last_five_minute": history.traffic.as_ref()
                .and_then(|traffic| traffic.five_minute.last()),
            "last_daily": history.traffic.as_ref()
                .and_then(|traffic| traffic.daily.last()),
        })
    });
    let path_health = serde_json::to_value(mesh)?;
    let mut live_records = [
        source_record(
            "runtime.v1",
            &state.cluster.node_id,
            now,
            serde_json::to_value(runtime)?,
            false,
        ),
        source_record(
            "traffic.v1",
            &state.cluster.node_id,
            now,
            traffic.unwrap_or(serde_json::Value::Null),
            false,
        ),
        source_record(
            "path_health.v1",
            &state.cluster.node_id,
            now,
            path_health,
            false,
        ),
        source_record(
            "ip_usage.v1",
            &state.cluster.node_id,
            now,
            inbound_ip,
            false,
        ),
        source_record(
            "connections.v1",
            &state.cluster.node_id,
            now,
            connections,
            false,
        ),
    ]
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    #[cfg(feature = "resource-fixture")]
    if let Some(payload_bytes) = std::env::var("XP_RESOURCE_FIXTURE_PAYLOAD_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0 && *value <= MAX_SOURCE_PAYLOAD_BYTES.saturating_sub(1024))
    {
        live_records.push(source_record_with_key(
            "runtime.v1",
            &state.cluster.node_id,
            now,
            format!("resource-fixture:{now}").into_bytes(),
            serde_json::json!({"fixture": "x".repeat(payload_bytes)}),
            false,
        )?);
    }
    if let Some(history) = history.as_ref() {
        for user_id in &history.user_traffic_users {
            live_records.push(source_record_with_key(
                "traffic.v1",
                &state.cluster.node_id,
                now,
                format!("node-history:user:{user_id}:current").into_bytes(),
                serde_json::json!({
                    "user_id": user_id,
                    "node_id": state.cluster.node_id,
                    "observed_at_unix_seconds": now,
                }),
                false,
            )?);
        }
    }
    let records = source_records_with_deletion_generations(
        &state.cluster.node_id,
        now,
        deletion_markers
            .iter()
            .map(|marker| {
                (
                    marker.schema_id.clone(),
                    marker.record_key.clone(),
                    marker.target_node_id().map(str::to_owned),
                    marker.generation,
                )
            })
            .collect(),
        live_records,
    )?;
    let mut records = records;
    for pending in &pending_uptime_observations {
        let payload =
            crate::uptime_monitor::UptimeHistoryPayload::from_observation(&pending.observation);
        records.push(source_record_with_key_for_subject(
            crate::uptime_monitor::UPTIME_HISTORY_SCHEMA,
            &pending.observation.monitor_id,
            &pending.observation.observer_node_id,
            pending.observation.observed_at_unix_seconds,
            pending.id.as_bytes().to_vec(),
            serde_json::to_value(payload)?,
            false,
        )?);
    }
    let resource_rollup_buckets = pending_resource_rollups
        .iter()
        .map(|rollup| rollup.bucket_start_unix_seconds)
        .collect::<Vec<_>>();
    // Re-evaluate after every await and immediately before serialization so a capability or
    // membership change cannot be overtaken by the rest of the source build.
    let resource_xp_proxy_role = if pending_resource_rollups.is_empty() {
        false
    } else {
        resource_xp_proxy_role_supported(state).await
    };
    for mut rollup in pending_resource_rollups {
        if !resource_xp_proxy_role {
            rollup.strip_xp_proxy_role();
        }
        let bucket = rollup.bucket_start_unix_seconds;
        let subject_node_id = rollup.node_id.clone();
        let payload = crate::resource_monitoring::ResourceHistoryPayload::Rollup {
            resolution: "1m".to_string(),
            rollup,
        };
        records.push(source_record_with_key_for_subject(
            crate::resource_monitoring::RESOURCE_HISTORY_SCHEMA,
            &subject_node_id,
            &state.cluster.node_id,
            u64::try_from(bucket).unwrap_or_default(),
            format!("resource:{bucket}").into_bytes(),
            serde_json::to_value(payload)?,
            false,
        )?);
    }
    let resource_gap_ids = pending_resource_gaps
        .iter()
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    for (_, gap) in pending_resource_gaps {
        let payload = crate::resource_monitoring::ResourceHistoryPayload::CaptureGap {
            resolution: "1m".to_string(),
            gap: gap.clone(),
        };
        records.push(source_record_with_key_for_subject(
            crate::resource_monitoring::RESOURCE_HISTORY_SCHEMA,
            &state.cluster.node_id,
            &state.cluster.node_id,
            u64::try_from(gap.to_bucket_start_unix_seconds).unwrap_or_default(),
            format!(
                "resource-gap:{}:{}",
                gap.from_bucket_start_unix_seconds, gap.to_bucket_start_unix_seconds
            )
            .into_bytes(),
            serde_json::to_value(payload)?,
            false,
        )?);
    }
    let data_dir = state.config.data_dir.clone();
    let node_id = state.cluster.node_id.clone();
    let tcp_connection_daily = match tokio::task::spawn_blocking(move || {
        crate::tcp_connection_history::pending_daily_payloads(&data_dir, &node_id, 16)
    })
    .await
    {
        Ok(Ok(rows)) => rows,
        Ok(Err(err)) => {
            tracing::warn!(%err, "failed to load pending tcp connection daily buckets");
            Vec::new()
        }
        Err(err) => {
            tracing::warn!(%err, "tcp connection daily load task failed");
            Vec::new()
        }
    };
    let tcp_connection_daily_buckets = tcp_connection_daily
        .iter()
        .map(|(bucket, _)| *bucket)
        .collect::<Vec<_>>();
    for (bucket, payload) in tcp_connection_daily {
        let start = u64::try_from(bucket).unwrap_or_default();
        records.push(source_record_with_key_for_subject(
            crate::tcp_connection_history::TCP_CONNECTION_HISTORY_SCHEMA,
            &state.cluster.node_id,
            &state.cluster.node_id,
            start,
            crate::tcp_connection_history::daily_record_key(&state.cluster.node_id, start),
            payload,
            false,
        )?);
    }
    // Claim the pending capture gaps only after every other record is built so an earlier
    // failure cannot leave them claimed; the claim freezes their ranges while the segment is
    // queued, and any error below returns them to pending.
    let pending_uptime_capture_gaps = if uptime_quarantined {
        Vec::new()
    } else {
        state.uptime.claim_pending_capture_gaps(512).await?
    };
    let gap_records = (|| -> anyhow::Result<Vec<SyncRecord>> {
        let mut gap_records = Vec::with_capacity(pending_uptime_capture_gaps.len());
        for pending in &pending_uptime_capture_gaps {
            let payload = crate::uptime_monitor::UptimeHistoryPayload::from_capture_gap(
                pending.monitor_id.clone(),
                pending.revision,
                pending.observer_node_id.clone(),
                pending.range.clone(),
            );
            gap_records.push(source_record_with_key_for_subject(
                crate::uptime_monitor::UPTIME_HISTORY_SCHEMA,
                &pending.monitor_id,
                &pending.observer_node_id,
                pending.range.end_slot_unix_seconds,
                pending.id.as_bytes().to_vec(),
                serde_json::to_value(payload)?,
                false,
            )?);
        }
        Ok(gap_records)
    })();
    let gap_records = match gap_records {
        Ok(gap_records) => gap_records,
        Err(error) => {
            let ids = pending_uptime_capture_gaps
                .iter()
                .map(|pending| pending.id.clone())
                .collect::<Vec<_>>();
            if let Err(cleanup) = state.uptime.release_capture_gaps(&ids).await {
                tracing::warn!(
                    error = %cleanup,
                    "releasing uptime capture gaps failed after record build error"
                );
            }
            return Err(error);
        }
    };
    records.extend(gap_records);
    Ok(SourceRecordBatch {
        records: Some(records),
        deletion_markers,
        deletion_snapshot_version,
        uptime_observation_ids: pending_uptime_observations
            .into_iter()
            .map(|pending| pending.id)
            .collect(),
        uptime_capture_gap_ids: pending_uptime_capture_gaps
            .into_iter()
            .map(|pending| pending.id)
            .collect(),
        resource_rollup_buckets,
        resource_gap_ids,
        tcp_connection_daily_buckets,
    })
}

#[cfg(test)]
pub(super) fn source_records_with_deletions(
    node_id: &str,
    now: u64,
    deletion_markers: Vec<(String, Vec<u8>, Option<String>)>,
    live_records: Vec<SyncRecord>,
) -> anyhow::Result<Vec<SyncRecord>> {
    source_records_with_deletion_generations(
        node_id,
        now,
        deletion_markers
            .into_iter()
            .map(|(schema, key, target)| (schema, key, target, 0))
            .collect(),
        live_records,
    )
}

pub(super) fn source_records_with_deletion_generations(
    node_id: &str,
    now: u64,
    deletion_markers: Vec<(String, Vec<u8>, Option<String>, u64)>,
    live_records: Vec<SyncRecord>,
) -> anyhow::Result<Vec<SyncRecord>> {
    let mut tombstones = deletion_markers
        .into_iter()
        .map(|(schema_id, record_key, target_node_id, generation)| {
            let target_node_id = target_node_id.as_deref().unwrap_or(node_id);
            source_record_with_key_for_subject(
                &schema_id,
                target_node_id,
                target_node_id,
                now,
                record_key,
                serde_json::json!({
                    "deleted_at_unix_seconds": now,
                    "deletion_generation": generation,
                }),
                true,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    tombstones.extend(live_records);
    Ok(tombstones)
}

#[cfg(test)]
mod tests {
    use super::{
        all_xp_proxy_role_supported, report_supports_xp_proxy_role, source_collector_repository_ids,
    };
    use crate::{
        control_plane_mesh::MeshPeerTarget, mesh_telemetry::MeshPeerReason,
        state::history_repository::replica::rendezvous_collectors,
    };

    #[test]
    fn stale_capability_report_still_proves_build_support() {
        let report = crate::capability_evidence::NodeCapabilityReport::new(
            "3.52.0",
            vec![crate::resource_monitoring::RESOURCE_XP_PROXY_ROLE_CAPABILITY.to_string()],
            "2020-01-01T00:00:00Z".to_string(),
        );
        assert!(report_supports_xp_proxy_role(Some(&report)));
        assert!(!report_supports_xp_proxy_role(None));

        let mut without_capability = report;
        without_capability.capabilities.clear();
        assert!(!report_supports_xp_proxy_role(Some(&without_capability)));
    }

    #[test]
    fn ready_repository_scope_requires_each_report() {
        let mut reports = std::collections::BTreeMap::new();
        reports.insert(
            "repo-a".to_string(),
            crate::capability_evidence::NodeCapabilityReport::new(
                "3.52.0",
                vec![crate::resource_monitoring::RESOURCE_XP_PROXY_ROLE_CAPABILITY.to_string()],
                "2020-01-01T00:00:00Z".to_string(),
            ),
        );
        assert!(all_xp_proxy_role_supported(
            "local",
            &["local".to_string(), "repo-a".to_string()],
            &reports,
        ));
        assert!(!all_xp_proxy_role_supported(
            "local",
            &["local".to_string(), "repo-b".to_string()],
            &reports,
        ));
    }

    #[test]
    fn metadata_gap_uses_only_available_ready_peers_for_source_assignment() {
        let ready = vec![
            xp_test_fixtures::primary_node_id().to_owned(),
            xp_test_fixtures::secondary_node_id().to_owned(),
            xp_test_fixtures::tertiary_node_id().to_owned(),
        ];
        let reachable = MeshPeerTarget {
            node_id: xp_test_fixtures::secondary_node_id().to_owned(),
            node_name: xp_test_fixtures::secondary_node_name().to_owned(),
            mesh_base_url: xp_test_fixtures::none(),
            endpoint_transport: None,
            endpoint_fingerprint: None,
            mesh_reason: MeshPeerReason::MissingEndpoint,
            public_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
        };
        let collector_ids = source_collector_repository_ids(&ready, &[reachable])
            .expect("a reachable peer permits source delivery");

        assert_eq!(
            collector_ids,
            vec![xp_test_fixtures::secondary_node_id().to_owned()]
        );
        assert_eq!(
            rendezvous_collectors("source-a", &collector_ids).expect("available assignment"),
            rendezvous_collectors(
                "source-a",
                &[xp_test_fixtures::secondary_node_id().to_owned()]
            )
            .expect("available assignment"),
        );
    }

    #[test]
    fn stale_primary_and_standby_do_not_block_available_collector() {
        let ready = vec![
            xp_test_fixtures::primary_node_id().to_owned(),
            xp_test_fixtures::secondary_node_id().to_owned(),
            xp_test_fixtures::tertiary_node_id().to_owned(),
        ];
        let reachable = MeshPeerTarget {
            node_id: xp_test_fixtures::secondary_node_id().to_owned(),
            node_name: xp_test_fixtures::secondary_node_name().to_owned(),
            mesh_base_url: xp_test_fixtures::none(),
            endpoint_transport: None,
            endpoint_fingerprint: None,
            mesh_reason: MeshPeerReason::MissingEndpoint,
            public_base_url: xp_test_fixtures::secondary_api_url().to_owned(),
        };

        let collector_ids = source_collector_repository_ids(&ready, &[reachable])
            .expect("available collector remains eligible");

        assert_eq!(
            collector_ids,
            vec![xp_test_fixtures::secondary_node_id().to_owned()]
        );
        assert_eq!(
            rendezvous_collectors("source-a", &collector_ids).expect("available assignment"),
            rendezvous_collectors(
                "source-a",
                &[xp_test_fixtures::secondary_node_id().to_owned()]
            )
            .expect("available assignment"),
        );
    }

    #[test]
    fn metadata_gap_with_no_reachable_peer_pauses_source_capture() {
        let ready = vec![xp_test_fixtures::primary_node_id().to_owned()];
        assert!(source_collector_repository_ids(&ready, &[]).is_none());
    }
}
