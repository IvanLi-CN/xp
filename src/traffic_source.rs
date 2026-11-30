//! Reads one Traffic Sample from this node's ingress runtime.
//!
//! A sample is the cumulative uplink/downlink byte counters of every membership on
//! this node at one instant. Xray exposes them through its gRPC stats service;
//! `xp-proxy` exposes them through its control socket. The source is derived from the
//! node's Ingress Runtime and never inferred from which endpoint happens to answer:
//! mixing two counter chains into one series would silently fabricate traffic.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::PathBuf,
};

use tracing::warn;

use crate::{
    config::Config,
    ingress_runtime::{self, IngressRuntime},
    state::{JsonSnapshotStore, membership_key},
    xray,
};

/// Which data plane a Traffic Sample was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficSource {
    Xray,
    XpProxy,
}

/// One node's resolved Traffic Source.
///
/// Resolution happens once per sample so one tick never mixes two counter chains,
/// and tests can inject a source without mutating process environment variables.
#[derive(Debug, Clone)]
pub struct TrafficSourceSelection {
    pub source: TrafficSource,
    pub xray_api_addr: SocketAddr,
    pub control_socket: PathBuf,
}

impl TrafficSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xray => "xray",
            Self::XpProxy => "xp-proxy",
        }
    }
}

/// Whether a sample could be taken at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingState {
    /// The source answered; per-membership counters are meaningful.
    Active,
    /// The source exists but could not be read now. Retried on the next sample.
    Unavailable,
    /// The source cannot report per-membership counters at all.
    Unsupported,
}

/// The sampling outcome recorded alongside each Traffic Sample.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrafficSampling {
    pub state: SamplingState,
    pub source: TrafficSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl TrafficSampling {
    pub fn active(source: TrafficSource) -> Self {
        Self {
            state: SamplingState::Active,
            source,
            detail: None,
        }
    }

    pub fn unavailable(source: TrafficSource, detail: impl Into<String>) -> Self {
        Self {
            state: SamplingState::Unavailable,
            source,
            detail: Some(detail.into()),
        }
    }

    pub fn unsupported(source: TrafficSource, detail: impl Into<String>) -> Self {
        Self {
            state: SamplingState::Unsupported,
            source,
            detail: Some(detail.into()),
        }
    }

    pub fn is_active(&self) -> bool {
        self.state == SamplingState::Active
    }
}

/// One membership's cumulative counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipTotals {
    pub membership_key: String,
    pub user_id: Option<String>,
    pub is_probe: bool,
    pub uplink_total: u64,
    pub downlink_total: u64,
    /// This membership is outside the source's Traffic Scope; its counters are not
    /// meaningful and must not become a zero-traffic bucket.
    pub scope_excluded: bool,
}

/// The result of one sampling attempt.
#[derive(Debug, Clone)]
pub struct TrafficSample {
    pub sampling: TrafficSampling,
    pub totals: Vec<MembershipTotals>,
    /// Real users whose counters could not be read individually.
    pub unavailable_users: BTreeSet<String>,
    pub warnings: Vec<String>,
}

impl TrafficSample {
    /// A sample is complete only when nothing degraded it.
    pub fn is_complete(&self) -> bool {
        self.sampling.is_active() && self.unavailable_users.is_empty() && self.warnings.is_empty()
    }
}

/// One membership as this node currently knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMembership {
    pub membership_key: String,
    pub user_id: String,
    pub endpoint_id: String,
    pub is_probe: bool,
}

impl LocalMembership {
    pub fn new(user_id: &str, endpoint_id: &str) -> Self {
        Self {
            membership_key: membership_key(user_id, endpoint_id),
            user_id: user_id.to_owned(),
            endpoint_id: endpoint_id.to_owned(),
            is_probe: user_id == crate::endpoint_probe::PROBE_USER_ID,
        }
    }
}

/// Collects this node's memberships from the control-plane state.
pub fn local_memberships(store: &JsonSnapshotStore, local_node_id: &str) -> Vec<LocalMembership> {
    let mut memberships = store
        .state()
        .node_user_endpoint_memberships
        .iter()
        .filter(|membership| membership.node_id == local_node_id)
        .map(|membership| LocalMembership::new(&membership.user_id, &membership.endpoint_id))
        .collect::<Vec<_>>();
    memberships.sort_by(|left, right| left.membership_key.cmp(&right.membership_key));
    memberships
}

/// Resolves the node's current Traffic Source.
pub fn resolve(config: &Config) -> Result<TrafficSourceSelection, TrafficSampling> {
    let source = match ingress_runtime::selected() {
        Ok(source) => source,
        Err(error) => {
            // An unreadable runtime state is a real misconfiguration. Report it as an
            // unsupported source rather than guessing which data plane is live.
            return Err(TrafficSampling::unsupported(
                TrafficSource::Xray,
                format!("ingress runtime state is unreadable: {error}"),
            ));
        }
    };
    Ok(TrafficSourceSelection {
        source: match source {
            IngressRuntime::Xray => TrafficSource::Xray,
            IngressRuntime::XpProxy => TrafficSource::XpProxy,
        },
        xray_api_addr: config.xray_api_addr,
        control_socket: ingress_runtime::control_socket_path(),
    })
}

/// Reads one Traffic Sample for `memberships` from the selected ingress runtime.
pub async fn collect(
    config: &Config,
    memberships: &[LocalMembership],
) -> Result<TrafficSample, TrafficSampling> {
    let selection = resolve(config)?;
    collect_with(&selection, memberships).await
}

/// Reads one Traffic Sample from an already resolved source.
pub async fn collect_with(
    selection: &TrafficSourceSelection,
    memberships: &[LocalMembership],
) -> Result<TrafficSample, TrafficSampling> {
    match selection.source {
        TrafficSource::Xray => collect_xray(selection.xray_api_addr, memberships).await,
        TrafficSource::XpProxy => collect_xp_proxy(&selection.control_socket, memberships).await,
    }
}

async fn collect_xray(
    xray_api_addr: SocketAddr,
    memberships: &[LocalMembership],
) -> Result<TrafficSample, TrafficSampling> {
    if memberships.is_empty() {
        return Ok(empty_sample(TrafficSource::Xray));
    }
    let mut client = match xray::connect(xray_api_addr).await {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "traffic sample skipped: xray connect failed");
            return Err(TrafficSampling::unavailable(
                TrafficSource::Xray,
                format!("xray stats are unreachable: {error}"),
            ));
        }
    };

    let mut totals = Vec::new();
    let mut unavailable_users = BTreeSet::new();
    let mut warnings = Vec::new();
    for membership in memberships {
        let email = xray_stat_email(&membership.user_id, &membership.endpoint_id);
        match client.get_user_traffic_totals(&email).await {
            Ok((uplink, downlink)) => totals.push(MembershipTotals {
                membership_key: membership.membership_key.clone(),
                user_id: (!membership.is_probe).then(|| membership.user_id.clone()),
                is_probe: membership.is_probe,
                uplink_total: uplink,
                downlink_total: downlink,
                scope_excluded: false,
            }),
            Err(error) => {
                if !membership.is_probe {
                    unavailable_users.insert(membership.user_id.clone());
                }
                warnings.push(format!(
                    "traffic sample unavailable for {}: {error}",
                    membership.membership_key
                ));
                warn!(
                    membership_key = %membership.membership_key,
                    %error,
                    "traffic stat read failed"
                );
            }
        }
    }
    Ok(TrafficSample {
        sampling: TrafficSampling::active(TrafficSource::Xray),
        totals,
        unavailable_users,
        warnings,
    })
}

async fn collect_xp_proxy(
    socket: &std::path::Path,
    memberships: &[LocalMembership],
) -> Result<TrafficSample, TrafficSampling> {
    if memberships.is_empty() {
        return Ok(empty_sample(TrafficSource::XpProxy));
    }
    let stats = match crate::native_proxy_supervisor::read_membership_stats(socket).await {
        Ok(stats) => stats,
        Err(error) => return Err(error),
    };

    Ok(xp_proxy_sample(join_membership_stats(memberships, &stats)))
}

/// The result of joining a Traffic Source's counters onto this node's memberships.
pub struct MembershipJoin {
    pub totals: Vec<MembershipTotals>,
    /// Endpoint id -> number of memberships the source does not count.
    pub uncounted_endpoints: BTreeMap<String, usize>,
}

/// Joins proxy-reported counters onto this node's memberships.
///
/// The proxy names every membership it serves, even before a byte moves, so presence in
/// `stats` means "counted" (zero included) and absence means "outside the Traffic Scope".
pub fn join_membership_stats(
    memberships: &[LocalMembership],
    stats: &[xp_proxy_core::MembershipTrafficStats],
) -> MembershipJoin {
    let by_member = stats
        .iter()
        .map(|stat| {
            (
                (stat.user_id.as_str(), stat.endpoint_id.as_str()),
                (stat.uplink_total, stat.downlink_total),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut totals = Vec::with_capacity(memberships.len());
    let mut uncounted_endpoints = BTreeMap::<String, usize>::new();
    for membership in memberships {
        let reported = by_member
            .get(&(membership.user_id.as_str(), membership.endpoint_id.as_str()))
            .copied();
        if reported.is_none() {
            *uncounted_endpoints
                .entry(membership.endpoint_id.clone())
                .or_insert(0) += 1;
        }
        let (uplink_total, downlink_total) = reported.unwrap_or((0, 0));
        totals.push(MembershipTotals {
            membership_key: membership.membership_key.clone(),
            user_id: (!membership.is_probe).then(|| membership.user_id.clone()),
            is_probe: membership.is_probe,
            uplink_total,
            downlink_total,
            scope_excluded: reported.is_none(),
        });
    }
    MembershipJoin {
        totals,
        uncounted_endpoints,
    }
}

fn xp_proxy_sample(join: MembershipJoin) -> TrafficSample {
    let warnings = join
        .uncounted_endpoints
        .iter()
        .map(|(endpoint_id, count)| {
            format!(
                "endpoint {endpoint_id} is outside the xp-proxy traffic scope; \
                 {count} membership{} not counted",
                if *count == 1 { " is" } else { "s are" }
            )
        })
        .collect();
    TrafficSample {
        sampling: TrafficSampling::active(TrafficSource::XpProxy),
        totals: join.totals,
        unavailable_users: BTreeSet::new(),
        warnings,
    }
}

fn empty_sample(source: TrafficSource) -> TrafficSample {
    TrafficSample {
        sampling: TrafficSampling::active(source),
        totals: Vec::new(),
        unavailable_users: BTreeSet::new(),
        warnings: Vec::new(),
    }
}

/// Xray keys per-user stats by this exact string. It stays confined to the Xray path.
fn xray_stat_email(user_id: &str, endpoint_id: &str) -> String {
    crate::state::membership_xray_email(user_id, endpoint_id)
}

#[cfg(test)]
#[path = "traffic_source_rollup_tests.rs"]
mod rollup_tests;
#[cfg(test)]
mod tests;
