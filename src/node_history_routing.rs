//! Turns one Traffic Source reading into a rollup-ready Traffic Sample.
//!
//! This module owns the glue between the control-plane state (which memberships
//! exist, which quota cycle applies) and the ingress-runtime reader, so the rollup
//! math in `node_history` stays independent of where counters came from.

use std::{collections::BTreeMap, sync::Arc};

use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

use crate::{
    config::Config,
    node_history::{
        NodeTrafficSample, NodeTrafficTotals, TrafficSample, traffic_cycle_for_node,
        traffic_cycle_for_user,
    },
    state::JsonSnapshotStore,
    traffic_source,
};

/// Collects one Traffic Sample for this node and shapes it for the rollup.
///
/// A degraded source produces [`TrafficSample::degraded`]: the rollup records the
/// Sampling State but writes no bucket, so an unreadable source never becomes zero
/// traffic.
pub(crate) async fn collect_local_traffic_sample(
    config: &Config,
    store: &Arc<Mutex<JsonSnapshotStore>>,
    local_node_id: &str,
    bucket_start: DateTime<Utc>,
) -> TrafficSample {
    let (memberships, node, users) = {
        let store = store.lock().await;
        (
            traffic_source::local_memberships(&store, local_node_id),
            store.get_node(local_node_id),
            store.list_users(),
        )
    };
    let cycles = |sample: NodeTrafficSample| NodeTrafficSample {
        cycle: node
            .as_ref()
            .and_then(|node| traffic_cycle_for_node(node, bucket_start)),
        user_cycles: users
            .iter()
            .filter_map(|user| {
                traffic_cycle_for_user(user, bucket_start)
                    .map(|cycle| (user.user_id.clone(), cycle))
            })
            .collect(),
        ..sample
    };

    match traffic_source::collect(config, &memberships).await {
        Ok(collected) => {
            let complete = collected.is_complete();
            TrafficSample::collected(
                collected.sampling.clone(),
                cycles(NodeTrafficSample {
                    totals: collected
                        .totals
                        .into_iter()
                        .map(|totals| NodeTrafficTotals {
                            membership_key: totals.membership_key,
                            user_id: totals.user_id,
                            is_probe: totals.is_probe,
                            uplink_total: totals.uplink_total,
                            downlink_total: totals.downlink_total,
                            scope_excluded: totals.scope_excluded,
                        })
                        .collect(),
                    unavailable_users: collected.unavailable_users,
                    complete,
                    warnings: collected.warnings,
                    cycle: None,
                    user_cycles: BTreeMap::new(),
                }),
            )
        }
        Err(sampling) => TrafficSample::degraded(sampling),
    }
}

/// Picks the most degraded Sampling State so a fleet-wide view never hides a node
/// that cannot report traffic.
pub(crate) fn worst_sampling<'a>(
    statuses: impl Iterator<Item = &'a crate::traffic_source::TrafficSampling>,
) -> Option<crate::traffic_source::TrafficSampling> {
    use crate::traffic_source::SamplingState;
    let severity = |state: SamplingState| match state {
        SamplingState::Active => 0u8,
        SamplingState::Unavailable => 1,
        SamplingState::Unsupported => 2,
    };
    statuses
        .max_by_key(|status| severity(status.state))
        .cloned()
}
