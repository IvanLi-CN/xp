//! One minute of Inbound IP Usage sampling for the quota worker.

use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;
use tracing::warn;

use crate::{
    config::Config,
    inbound_ip_usage::InboundIpMinuteSample,
    ip_geo_db::{IpGeoSource, SharedGeoResolver},
    state::{JsonSnapshotStore, membership_xray_email},
    traffic_source::{TrafficSource, TrafficSourceSelection},
    xray,
};

use super::MembershipQuotaSnapshot;

pub(super) async fn sample_online_ip_usage(
    store: &Arc<Mutex<JsonSnapshotStore>>,
    geo_resolver: &SharedGeoResolver,
    config: &Config,
    snapshots: &[MembershipQuotaSnapshot],
    selection: &TrafficSourceSelection,
    sample_minute: DateTime<Utc>,
) {
    let mut online_samples = Vec::new();
    // Online IPs are an Xray-only capability. A native node has no such source,
    // so the minute is explicitly unavailable rather than empty.
    let mut online_stats_unavailable = selection.source == TrafficSource::XpProxy;
    let mut minute_client = if online_stats_unavailable {
        None
    } else {
        match xray::connect(config.xray_api_addr).await {
            Ok(client) => Some(client),
            Err(err) => {
                warn!(%err, "quota tick: xray connect failed for online ip usage sampling");
                online_stats_unavailable = true;
                None
            }
        }
    };

    if let Some(client) = minute_client.as_mut()
        && !online_stats_unavailable
    {
        for snapshot in snapshots.iter().filter(|snapshot| snapshot.served) {
            let email = membership_xray_email(&snapshot.user_id, &snapshot.endpoint_id);
            let empty_sample = || InboundIpMinuteSample {
                membership_key: snapshot.membership_key.clone(),
                user_id: snapshot.user_id.clone(),
                node_id: snapshot.node_id.clone(),
                endpoint_id: snapshot.endpoint_id.clone(),
                endpoint_tag: snapshot.endpoint_tag.clone().unwrap_or_default(),
                ips: Vec::new(),
            };

            match client.get_user_online_ip_list(&email).await {
                Ok(ips) => online_samples.push(InboundIpMinuteSample {
                    membership_key: snapshot.membership_key.clone(),
                    user_id: snapshot.user_id.clone(),
                    node_id: snapshot.node_id.clone(),
                    endpoint_id: snapshot.endpoint_id.clone(),
                    endpoint_tag: snapshot.endpoint_tag.clone().unwrap_or_default(),
                    ips: ips.into_iter().collect(),
                }),
                Err(status) if status.code() == tonic::Code::Unimplemented => {
                    online_stats_unavailable = true;
                    warn!(
                        membership_key = %snapshot.membership_key,
                        %status,
                        "quota tick: xray online stats are unavailable"
                    );
                    break;
                }
                Err(status) if xray::is_not_found(&status) => {
                    match client.get_user_online_count(&email).await {
                        Ok(Some(0)) => online_samples.push(empty_sample()),
                        Ok(Some(count)) => {
                            online_stats_unavailable = true;
                            warn!(
                                membership_key = %snapshot.membership_key,
                                online_count = count,
                                "quota tick: xray online ip list missing \
                            while online count is non-zero"
                            );
                            break;
                        }
                        Ok(None) => online_samples.push(empty_sample()),
                        Err(count_status) if count_status.code() == tonic::Code::Unimplemented => {
                            online_stats_unavailable = true;
                            warn!(
                                membership_key = %snapshot.membership_key,
                                status = %count_status,
                                "quota tick: xray online stats are unavailable"
                            );
                            break;
                        }
                        Err(count_status) => {
                            warn!(
                                membership_key = %snapshot.membership_key,
                                status = %count_status,
                                "quota tick: xray get_user_online_count failed after missing \
                            online ip list"
                            );
                            online_stats_unavailable = true;
                            break;
                        }
                    }
                }
                Err(status) => {
                    warn!(
                        membership_key = %snapshot.membership_key,
                        %status,
                        "quota tick: xray get_user_online_ip_list failed"
                    );
                    online_stats_unavailable = true;
                    break;
                }
            }
        }
    }

    let lookup_candidates =
        if online_stats_unavailable || geo_resolver.ip_geo_source() == IpGeoSource::Missing {
            Vec::new()
        } else {
            let store_guard = store.lock().await;
            store_guard.collect_inbound_ip_usage_lookup_candidates(sample_minute, &online_samples)
        };
    if !lookup_candidates.is_empty() {
        geo_resolver.enqueue_pending_ips(&lookup_candidates).await;
    }
    if geo_resolver.ip_geo_source() != IpGeoSource::Missing
        && geo_resolver.has_pending_ips().await
        && let Some(prime_guard) = geo_resolver.begin_prime()
    {
        let store = store.clone();
        let geo_resolver = geo_resolver.clone();
        let task = tokio::spawn(async move {
            let _prime_guard = prime_guard;
            let candidates = geo_resolver.drain_pending_ips().await;
            if candidates.is_empty() {
                return;
            }
            if let Err(err) = geo_resolver.prime_ips(candidates.clone()).await {
                warn!(%err, "quota tick: country.is lookup failed");
            }

            let mut store = store.lock().await;
            if let Err(err) = store.maybe_update_inbound_ip_usage(|usage| {
                usage.backfill_geo_for_ips(&candidates, &geo_resolver)
            }) {
                warn!(%err, "quota tick: failed to backfill inbound ip usage geo");
            }
            let unresolved = store
                .inbound_ip_usage()
                .collect_missing_geo_for_ips(&candidates);
            drop(store);
            if !unresolved.is_empty() {
                geo_resolver.enqueue_pending_ips(&unresolved).await;
            }
        });
        let _ = tokio::time::timeout(Duration::from_millis(200), task).await;
    }

    let mut store_guard = store.lock().await;
    if let Err(err) = store_guard.record_inbound_ip_usage_samples(
        sample_minute,
        online_stats_unavailable,
        if online_stats_unavailable {
            &[]
        } else {
            &online_samples
        },
        geo_resolver,
        geo_resolver.ip_geo_source() != IpGeoSource::Missing,
    ) {
        warn!(%err, "quota tick: failed to persist inbound ip usage snapshot");
    }
}
