//! Health probe target selection and Mihomo-faithful group runtime state.

use super::{CompiledGroups, GroupMember, effective_test_url, uses_test_url};
use crate::routing::ResolvedTarget;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

pub(super) const DEFAULT_TEST_URL: &str = "http://www.gstatic.com/generate_204";
pub const DEFAULT_PROBE_INTERVAL_SECS: u64 = 300;
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_MAX_FAILED_TIMES: u32 = 5;
pub const CONSECUTIVE_FAILURES_TO_MARK_UNHEALTHY: u32 = 3;
pub const FAST_RECHECK_DELAY_MS: u64 = 2_000;
pub(crate) const DIRECT_PROBE_ID: &str = "__xp_direct__";

pub fn default_group_lazy() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EndpointHealth {
    pub healthy: bool,
    pub latency_ms: u64,
}

/// Resolution result carrying visited dynamic groups for `onDialFailed` / `onDialSuccess`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub target: ResolvedTarget,
    pub dynamic_groups: Vec<String>,
}

/// Rule-mode DNS upstream decision distinguishing locked fail-closed `Reject` from fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuleDnsChoice {
    Endpoint { id: String, locked: bool },
    Reject,
}

/// Per-group passive failure-window state mirroring Mihomo `GroupBase`.
#[derive(Debug, Default)]
pub(super) struct GroupRuntime {
    fail_window: Mutex<(u32, Option<Instant>)>,
    failed_testing: AtomicBool,
}

impl GroupRuntime {
    pub(super) fn on_dial_success(&self) {
        if !self.failed_testing.load(Ordering::Acquire) {
            self.fail_window.lock().expect("fail_window").0 = 0;
        }
    }

    /// Records one dial failure and returns true if this call claimed an urgent recheck.
    pub(super) fn on_dial_failure(
        &self,
        now: Instant,
        timeout: Duration,
        max_failed_times: u32,
    ) -> bool {
        let threshold = max_failed_times.max(1);
        let should_trigger = if threshold == 1 {
            true
        } else {
            let mut window = self.fail_window.lock().expect("fail_window");
            window.0 = window.0.saturating_add(1);
            if window.0 == 1 {
                window.1 = Some(now);
                false
            } else if window
                .1
                .is_some_and(|first| now.saturating_duration_since(first) > timeout)
            {
                window.0 = 0;
                window.1 = None;
                false
            } else {
                window.0 >= threshold
            }
        };
        should_trigger && !self.failed_testing.swap(true, Ordering::AcqRel)
    }

    pub(super) fn finish_urgent(&self) {
        *self.fail_window.lock().expect("fail_window") = (0, None);
        self.failed_testing.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy)]
struct EndpointHealthEntry {
    healthy: bool,
    latency_ms: Option<u64>,
    consecutive_failures: u32,
}

impl EndpointHealthEntry {
    fn as_public(self) -> Option<EndpointHealth> {
        if self.healthy && self.latency_ms.is_none() {
            return None;
        }
        Some(EndpointHealth {
            healthy: self.healthy,
            latency_ms: self.latency_ms.unwrap_or(0),
        })
    }
}

/// Latest probe results keyed by `(endpoint id, test url)`. The core's health task writes;
/// group selection reads on each flow, so a dead member leaves rotation without a config
/// reload. Groups with different test URLs therefore keep independent health state.
#[derive(Debug, Default)]
pub struct HealthRegistry {
    endpoints: Mutex<BTreeMap<String, BTreeMap<String, EndpointHealthEntry>>>,
    group_touches: Mutex<BTreeMap<String, Instant>>,
    urgent_groups: Mutex<BTreeSet<String>>,
    urgent_notify: Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeRecordOutcome {
    pub needs_recheck: bool,
    pub prev_healthy: bool,
    pub prev_failures: u32,
    pub now_healthy: bool,
    pub now_failures: u32,
}

impl HealthRegistry {
    /// Sets an authoritative health state immediately (used by tests and explicit resets).
    pub fn record(&self, endpoint_id: &str, url: &str, healthy: bool, latency_ms: u64) {
        let consecutive_failures = if healthy {
            0
        } else {
            CONSECUTIVE_FAILURES_TO_MARK_UNHEALTHY
        };
        self.endpoints
            .lock()
            .expect("health registry")
            .entry(endpoint_id.to_owned())
            .or_default()
            .insert(
                url.to_owned(),
                EndpointHealthEntry {
                    healthy,
                    latency_ms: Some(latency_ms),
                    consecutive_failures,
                },
            );
    }

    /// Records one active probe result with consecutive-failure debouncing.
    ///
    /// Returns `true` when the endpoint is still treated as healthy after a transient failure
    /// and the scheduler should run a fast confirmation recheck.
    pub fn record_probe(&self, endpoint_id: &str, url: &str, ok: bool, latency_ms: u64) -> bool {
        self.record_probe_outcome(endpoint_id, url, ok, latency_ms)
            .needs_recheck
    }

    pub(crate) fn record_probe_outcome(
        &self,
        endpoint_id: &str,
        url: &str,
        ok: bool,
        latency_ms: u64,
    ) -> ProbeRecordOutcome {
        let mut guard = self.endpoints.lock().expect("health registry");
        let per_url = guard.entry(endpoint_id.to_owned()).or_default();
        let (prev_healthy, prev_failures) = per_url
            .get(url)
            .map(|entry| (entry.healthy, entry.consecutive_failures))
            .unwrap_or((true, 0));
        if ok {
            per_url.insert(
                url.to_owned(),
                EndpointHealthEntry {
                    healthy: true,
                    latency_ms: Some(latency_ms),
                    consecutive_failures: 0,
                },
            );
            return ProbeRecordOutcome {
                needs_recheck: false,
                prev_healthy,
                prev_failures,
                now_healthy: true,
                now_failures: 0,
            };
        }
        let entry = per_url
            .entry(url.to_owned())
            .or_insert(EndpointHealthEntry {
                healthy: true,
                latency_ms: None,
                consecutive_failures: 0,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let needs_recheck = if entry.consecutive_failures >= CONSECUTIVE_FAILURES_TO_MARK_UNHEALTHY
        {
            entry.healthy = false;
            entry.latency_ms = Some(latency_ms);
            false
        } else {
            entry.healthy
        };
        ProbeRecordOutcome {
            needs_recheck,
            prev_healthy,
            prev_failures,
            now_healthy: entry.healthy,
            now_failures: entry.consecutive_failures,
        }
    }

    pub fn endpoint(&self, endpoint_id: &str, url: Option<&str>) -> Option<EndpointHealth> {
        let url = url?;
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)?
            .get(url)
            .and_then(|entry| entry.as_public())
    }

    /// Mirrors Mihomo `AliveForTestUrl`: untested proxies default to `true`.
    pub fn alive_for_url(&self, endpoint_id: &str, url: Option<&str>) -> bool {
        let guard = self.endpoints.lock().expect("health registry");
        let Some(records) = guard.get(endpoint_id) else {
            return true;
        };
        if let Some(u) = url
            && let Some(health) = records.get(u).and_then(|entry| entry.as_public())
        {
            return health.healthy;
        }
        let mut measured = records.values().filter_map(|entry| entry.as_public());
        let Some(first) = measured.next() else {
            return true;
        };
        first.healthy || measured.any(|health| health.healthy)
    }

    pub fn is_known_healthy(&self, endpoint_id: &str) -> bool {
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)
            .is_some_and(|records| {
                records
                    .values()
                    .any(|health| health.healthy && health.latency_ms.is_some())
            })
    }

    pub fn is_known_unhealthy(&self, endpoint_id: &str) -> bool {
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)
            .is_some_and(|records| {
                let mut saw_measured = false;
                for public in records.values().filter_map(|entry| entry.as_public()) {
                    saw_measured = true;
                    if public.healthy {
                        return false;
                    }
                }
                saw_measured
            })
    }

    pub fn any_healthy_latency(&self, endpoint_id: &str) -> Option<u64> {
        let guard = self.endpoints.lock().expect("health registry");
        let records = guard.get(endpoint_id)?;
        for preferred in ["https://www.gstatic.com/generate_204", DEFAULT_TEST_URL] {
            if let Some(health) = records.get(preferred)
                && health.healthy
                && let Some(latency) = health.latency_ms
            {
                return Some(latency);
            }
        }
        records
            .values()
            .filter(|health| health.healthy)
            .filter_map(|health| health.latency_ms)
            .min()
    }

    /// Copies health records for endpoints whose server/transport identity is unchanged.
    pub fn filtered(&self, changed: &BTreeSet<String>) -> Self {
        let endpoints = self
            .endpoints
            .lock()
            .expect("health registry")
            .iter()
            .filter(|(endpoint_id, _)| !changed.contains(*endpoint_id))
            .map(|(endpoint_id, records)| (endpoint_id.clone(), records.clone()))
            .collect();
        let group_touches = self.group_touches.lock().expect("group_touches").clone();
        Self {
            endpoints: Mutex::new(endpoints),
            group_touches: Mutex::new(group_touches),
            urgent_groups: Mutex::new(BTreeSet::new()),
            urgent_notify: Notify::new(),
        }
    }

    pub fn touch_group(&self, group_name: &str, now: Instant) {
        self.group_touches
            .lock()
            .expect("group_touches")
            .insert(group_name.to_owned(), now);
    }

    pub fn was_group_touched_within(&self, group_name: &str, now: Instant, win: Duration) -> bool {
        self.group_touches
            .lock()
            .expect("group_touches")
            .get(group_name)
            .is_some_and(|last| now.saturating_duration_since(*last) < win)
    }

    pub fn request_urgent_group(&self, group_name: &str) {
        self.urgent_groups
            .lock()
            .expect("urgent_groups")
            .insert(group_name.to_owned());
        self.urgent_notify.notify_one();
    }

    pub fn take_urgent_groups(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.urgent_groups.lock().expect("urgent_groups"))
    }

    pub fn urgent_notify(&self) -> &Notify {
        &self.urgent_notify
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub endpoint_id: String,
    pub endpoint_fingerprint: String,
    pub url: String,
    pub interval_secs: u64,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupProbeSpec {
    pub group_name: String,
    pub url: String,
    pub interval_secs: u64,
    pub timeout_ms: u64,
    pub lazy: bool,
}

pub(crate) fn is_reserved_target_name(name: &str) -> bool {
    name.trim() == DIRECT_PROBE_ID
        || matches!(
            name.trim().to_ascii_uppercase().as_str(),
            "GLOBAL" | "DIRECT" | "REJECT" | "REJECT-DROP" | "PROXY"
        )
}

pub(crate) fn is_reserved_group_name(name: &str) -> bool {
    name.trim() == DIRECT_PROBE_ID
        || matches!(
            name.trim().to_ascii_uppercase().as_str(),
            "GLOBAL" | "DIRECT" | "REJECT" | "REJECT-DROP"
        )
}

pub(crate) fn is_builtin_member_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_uppercase().as_str(),
        "DIRECT" | "PROXY" | "REJECT" | "REJECT-DROP"
    )
}

impl CompiledGroups {
    /// Resolves `target` on real traffic, touching visited groups and collecting dynamic ones.
    pub fn resolve_target_with_chain(
        &self,
        target: &crate::routing::PolicyTarget,
    ) -> RouteDecision {
        let mut visited = BTreeSet::new();
        let mut dynamic_groups = Vec::new();
        let now = Instant::now();
        let resolved = match target {
            crate::routing::PolicyTarget::Direct => ResolvedTarget::Direct,
            crate::routing::PolicyTarget::Proxy => ResolvedTarget::Proxy,
            crate::routing::PolicyTarget::Reject => ResolvedTarget::Reject,
            crate::routing::PolicyTarget::Endpoint(id) => ResolvedTarget::Endpoint(id.clone()),
            crate::routing::PolicyTarget::Group(name) => {
                self.resolve_group_touch(name, &mut visited, &mut dynamic_groups, now, None)
            }
        };
        RouteDecision {
            target: resolved,
            dynamic_groups,
        }
    }

    fn resolve_group_touch(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        dynamic_groups: &mut Vec<String>,
        now: Instant,
        inherited_url: Option<&str>,
    ) -> ResolvedTarget {
        if !visited.insert(name.to_owned()) {
            return ResolvedTarget::Reject;
        }
        let Some(group) = self.groups.get(name) else {
            return ResolvedTarget::Reject;
        };
        self.health.touch_group(&group.name, now);
        if uses_test_url(group.kind) {
            dynamic_groups.push(group.name.clone());
        }
        let effective_url = effective_test_url(group, inherited_url);
        let member = self.choose_member(group, inherited_url, true);
        let resolved = match member {
            Some(GroupMember::Direct) => ResolvedTarget::Direct,
            Some(GroupMember::Proxy) => ResolvedTarget::Proxy,
            Some(GroupMember::Reject) => ResolvedTarget::Reject,
            Some(GroupMember::Endpoint(id)) => ResolvedTarget::Endpoint(id.clone()),
            Some(GroupMember::Group(child)) => self.resolve_group_touch(
                child.as_str(),
                visited,
                dynamic_groups,
                now,
                effective_url,
            ),
            None => ResolvedTarget::Reject,
        };
        visited.remove(name);
        resolved
    }

    pub fn on_dial_success(&self, dynamic_groups: &[String]) {
        for name in dynamic_groups {
            if let Some(group) = self.groups.get(name) {
                group.runtime.on_dial_success();
            }
        }
    }

    pub fn on_dial_failed(&self, dynamic_groups: &[String], err_msg: &str, now: Instant) {
        for name in dynamic_groups {
            let Some(group) = self.groups.get(name) else {
                continue;
            };
            let timeout_ms = group
                .timeout
                .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS)
                .clamp(500, 30_000);
            let triggered = group.runtime.on_dial_failure(
                now,
                Duration::from_millis(timeout_ms),
                group.max_failed_times,
            );
            if triggered {
                let lock_tag = if group.locked.is_some() {
                    " [locked dry-run]"
                } else {
                    ""
                };
                crate::client_log::warn(format!(
                    "group '{name}'{lock_tag} triggered health check \
                     (max-failed-times={} reached, err={err_msg})",
                    group.max_failed_times
                ));
                self.health.request_urgent_group(&group.name);
            }
        }
    }

    pub fn finish_urgent_group(&self, group_name: &str) {
        if let Some(group) = self.groups.get(group_name) {
            group.runtime.finish_urgent();
        }
    }

    /// Picks the active endpoint of the primary Mihomo entry group for `Rule`-mode DNS.
    #[cfg(test)]
    pub fn preferred_rule_dns_endpoint<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
    ) -> Option<String> {
        match self.preferred_rule_dns_choice(pools) {
            Some(RuleDnsChoice::Endpoint { id, .. }) => Some(id),
            Some(RuleDnsChoice::Reject) | None => None,
        }
    }

    /// Returns whether `endpoint_id` is pinned by a locked primary/fallback group for DNS.
    #[cfg(test)]
    pub fn is_rule_dns_locked<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
        endpoint_id: &str,
    ) -> bool {
        matches!(
            self.preferred_rule_dns_choice(pools),
            Some(RuleDnsChoice::Endpoint { id, locked: true }) if id == endpoint_id
        )
    }

    pub(crate) fn preferred_rule_dns_choice<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
    ) -> Option<RuleDnsChoice> {
        let is_primary = |name: &str| {
            name != "GLOBAL" && (name.contains("节点选择") || name.eq_ignore_ascii_case("PROXY"))
        };
        let is_fallback = |name: &str| {
            name != "GLOBAL" && (name.contains("漏网之鱼") || name.eq_ignore_ascii_case("FINAL"))
        };
        let mut saw_named_group = false;
        let mut first_candidate: Option<String> = None;
        for predicate in [
            is_primary as fn(&str) -> bool,
            is_fallback as fn(&str) -> bool,
        ] {
            for name in self.groups.keys() {
                if !predicate(name) {
                    continue;
                }
                saw_named_group = true;
                let target = crate::routing::PolicyTarget::Group(name.clone());
                let (resolved, locked) = self.resolve_target_readonly_with_lock(&target);
                match resolved {
                    ResolvedTarget::Endpoint(id) if pools.contains_key(&id) => {
                        if !self.health.is_known_unhealthy(&id) || locked {
                            return Some(RuleDnsChoice::Endpoint { id, locked });
                        }
                        if first_candidate.is_none() {
                            first_candidate = Some(id);
                        }
                    }
                    ResolvedTarget::Endpoint(_) | ResolvedTarget::Reject if locked => {
                        return Some(RuleDnsChoice::Reject);
                    }
                    _ => {}
                }
            }
        }
        if !saw_named_group {
            return None;
        }
        let mut keys: Vec<&String> = pools.keys().collect();
        keys.sort();
        if let Some(id) = keys.into_iter().find(|id| self.health.is_known_healthy(id)) {
            return Some(RuleDnsChoice::Endpoint {
                id: id.clone(),
                locked: false,
            });
        }
        first_candidate.map(|id| RuleDnsChoice::Endpoint { id, locked: false })
    }

    /// Picks a backup endpoint for `Rule`-mode DNS when `exclude_id` fails to connect.
    pub fn backup_rule_dns_endpoint<V>(
        &self,
        pools: &std::collections::HashMap<String, V>,
        exclude_id: &str,
    ) -> Option<String> {
        match self.preferred_rule_dns_choice(pools) {
            Some(RuleDnsChoice::Endpoint { locked: true, .. }) | Some(RuleDnsChoice::Reject) => {
                return None;
            }
            Some(RuleDnsChoice::Endpoint { id, locked: false }) if id != exclude_id => {
                return Some(id);
            }
            _ => {}
        }
        let mut candidates: Vec<&String> = pools
            .keys()
            .filter(|id| id.as_str() != exclude_id)
            .collect();
        candidates.sort();
        candidates
            .iter()
            .copied()
            .find(|id| self.health.is_known_healthy(id))
            .or_else(|| {
                candidates
                    .iter()
                    .copied()
                    .find(|id| !self.health.is_known_unhealthy(id))
            })
            .cloned()
    }

    pub fn probe_interval_secs(&self) -> u64 {
        self.groups
            .values()
            .filter(|group| uses_test_url(group.kind))
            .map(|group| group.interval.unwrap_or(DEFAULT_PROBE_INTERVAL_SECS))
            .min()
            .unwrap_or(DEFAULT_PROBE_INTERVAL_SECS)
            .clamp(5, 300)
    }

    /// Returns independent per-group health check specs matching Mihomo `HealthCheck`.
    pub fn group_probe_specs(&self) -> Vec<GroupProbeSpec> {
        let mut specs = Vec::new();
        for group in self.groups.values() {
            if !uses_test_url(group.kind) {
                continue;
            }
            let Some(url) = effective_test_url(group, None) else {
                continue;
            };
            let interval_secs = group.interval.unwrap_or(DEFAULT_PROBE_INTERVAL_SECS).max(5);
            let timeout_ms = group
                .timeout
                .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS)
                .clamp(500, 30_000);
            specs.push(GroupProbeSpec {
                group_name: group.name.clone(),
                url: url.to_owned(),
                interval_secs,
                timeout_ms,
                lazy: group.lazy,
            });
        }
        specs
    }

    pub fn should_run_periodic_probe(&self, group_name: &str, now: Instant) -> bool {
        let Some(group) = self.groups.get(group_name) else {
            return false;
        };
        if !group.lazy {
            return true;
        }
        let interval_secs = group.interval.unwrap_or(DEFAULT_PROBE_INTERVAL_SECS).max(5);
        self.health
            .was_group_touched_within(group_name, now, Duration::from_secs(interval_secs))
    }

    /// Resolves `group.members` for active probing. When a `fallback` group has degraded past
    /// higher-priority members, those skipped subtrees expand all reachable leaves (only the
    /// active branch of nested `select` groups) so a dead lazy child group can recover.
    pub fn direct_probe_targets_for_group(&self, group_name: &str) -> Vec<ProbeTarget> {
        let Some(group) = self.groups.get(group_name) else {
            return Vec::new();
        };
        if !uses_test_url(group.kind) {
            return Vec::new();
        }
        let Some(url) = effective_test_url(group, None) else {
            return Vec::new();
        };
        let interval_secs = group.interval.unwrap_or(DEFAULT_PROBE_INTERVAL_SECS).max(5);
        let timeout_ms = group
            .timeout
            .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS)
            .clamp(500, 30_000);
        let active_idx = if group.kind == super::GroupType::Fallback {
            group
                .members
                .iter()
                .position(|member| {
                    let mut visited = BTreeSet::new();
                    visited.insert(group.name.clone());
                    self.member_available(member)
                        && self.member_healthy_mode(member, Some(url), &mut visited, false)
                })
                .unwrap_or(group.members.len())
        } else {
            0
        };
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        for (idx, member) in group.members.iter().enumerate() {
            if idx < active_idx {
                let mut visited = BTreeSet::new();
                visited.insert(group.name.clone());
                self.collect_recovery_targets(member, url, &mut visited, &mut seen);
                continue;
            }
            match member {
                GroupMember::Direct => {
                    seen.insert((DIRECT_PROBE_ID.to_owned(), url.to_owned()));
                }
                GroupMember::Endpoint(id) if !self.unavailable.contains(id) => {
                    seen.insert((id.clone(), url.to_owned()));
                }
                GroupMember::Group(child) => {
                    let mut visited = BTreeSet::new();
                    visited.insert(group.name.clone());
                    if group.kind != super::GroupType::Fallback
                        && !self.member_healthy_mode(member, Some(url), &mut visited, false)
                    {
                        visited.clear();
                        visited.insert(group.name.clone());
                        self.collect_recovery_targets(member, url, &mut visited, &mut seen);
                        continue;
                    }
                    visited.clear();
                    visited.insert(group.name.clone());
                    match self.resolve_group_with_url(child, &mut visited, url, false) {
                        (ResolvedTarget::Endpoint(id), leaf_url)
                            if !self.unavailable.contains(&id) =>
                        {
                            seen.insert((id, leaf_url.to_owned()));
                        }
                        (ResolvedTarget::Direct, leaf_url) => {
                            seen.insert((DIRECT_PROBE_ID.to_owned(), leaf_url.to_owned()));
                        }
                        (
                            ResolvedTarget::Endpoint(_)
                            | ResolvedTarget::Proxy
                            | ResolvedTarget::Reject,
                            _,
                        ) => {}
                    }
                }
                GroupMember::Endpoint(_) | GroupMember::Proxy | GroupMember::Reject => {}
            }
        }
        // Keep probing the locked member's effective live leaf even when dry-run diverges.
        if let Some(locked_member) = &group.locked {
            match locked_member {
                GroupMember::Direct => {
                    seen.insert((DIRECT_PROBE_ID.to_owned(), url.to_owned()));
                }
                GroupMember::Endpoint(id) if !self.unavailable.contains(id) => {
                    seen.insert((id.clone(), url.to_owned()));
                }
                GroupMember::Group(child) => {
                    let mut visited = BTreeSet::new();
                    visited.insert(group.name.clone());
                    match self.resolve_group_with_url(child, &mut visited, url, true) {
                        (ResolvedTarget::Endpoint(id), leaf_url)
                            if !self.unavailable.contains(&id) =>
                        {
                            seen.insert((id, leaf_url.to_owned()));
                        }
                        (ResolvedTarget::Direct, leaf_url) => {
                            seen.insert((DIRECT_PROBE_ID.to_owned(), leaf_url.to_owned()));
                        }
                        (
                            ResolvedTarget::Endpoint(_)
                            | ResolvedTarget::Proxy
                            | ResolvedTarget::Reject,
                            _,
                        ) => {}
                    }
                }
                GroupMember::Endpoint(_) | GroupMember::Proxy | GroupMember::Reject => {}
            }
        }
        seen.into_iter()
            .map(|(endpoint_id, target_url)| ProbeTarget {
                endpoint_fingerprint: self
                    .endpoint_fingerprints
                    .get(&endpoint_id)
                    .cloned()
                    .unwrap_or_default(),
                endpoint_id,
                url: target_url,
                interval_secs,
                timeout_ms,
            })
            .collect()
    }

    fn resolve_group_with_url<'a>(
        &'a self,
        name: &str,
        visited: &mut BTreeSet<String>,
        inherited_url: &'a str,
        respect_locks: bool,
    ) -> (ResolvedTarget, &'a str) {
        if !visited.insert(name.to_owned()) {
            return (ResolvedTarget::Reject, inherited_url);
        }
        let result = match self.groups.get(name) {
            Some(group) => {
                let effective =
                    effective_test_url(group, Some(inherited_url)).unwrap_or(inherited_url);
                match self.choose_member_inner(
                    group,
                    Some(effective),
                    visited,
                    false,
                    respect_locks,
                ) {
                    Some(GroupMember::Direct) => (ResolvedTarget::Direct, effective),
                    Some(GroupMember::Proxy) => (ResolvedTarget::Proxy, effective),
                    Some(GroupMember::Reject) | None => (ResolvedTarget::Reject, effective),
                    Some(GroupMember::Endpoint(id)) => (ResolvedTarget::Endpoint(id), effective),
                    Some(GroupMember::Group(child)) => {
                        self.resolve_group_with_url(&child, visited, effective, respect_locks)
                    }
                }
            }
            None => (ResolvedTarget::Reject, inherited_url),
        };
        visited.remove(name);
        result
    }

    /// Collects every static `(endpoint_id, test_url, fingerprint)` reachable from any dynamic
    /// group, used to retain only still-valid entries in `RecheckQueue` across reloads.
    pub fn static_probe_target_keys(&self) -> BTreeSet<(String, String, String)> {
        let mut out = BTreeSet::new();
        for spec in self.group_probe_specs() {
            let Some(group) = self.groups.get(&spec.group_name) else {
                continue;
            };
            let mut seen = BTreeSet::new();
            let mut visited = BTreeSet::new();
            visited.insert(group.name.clone());
            for member in &group.members {
                self.collect_recovery_targets(member, &spec.url, &mut visited, &mut seen);
            }
            for (endpoint_id, target_url) in seen {
                let fp = self
                    .endpoint_fingerprints
                    .get(&endpoint_id)
                    .cloned()
                    .unwrap_or_default();
                out.insert((endpoint_id, target_url, fp));
            }
        }
        out
    }

    fn collect_recovery_targets(
        &self,
        member: &GroupMember,
        current_url: &str,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<(String, String)>,
    ) {
        match member {
            GroupMember::Direct => {
                out.insert((DIRECT_PROBE_ID.to_owned(), current_url.to_owned()));
            }
            GroupMember::Endpoint(id) if !self.unavailable.contains(id) => {
                out.insert((id.clone(), current_url.to_owned()));
            }
            GroupMember::Group(name) => {
                if !visited.insert(name.clone()) {
                    return;
                }
                if let Some(child) = self.groups.get(name) {
                    let child_url =
                        effective_test_url(child, Some(current_url)).unwrap_or(current_url);
                    if child.kind == super::GroupType::Select {
                        let chosen = [child.selected.as_ref(), child.default_selected.as_ref()]
                            .into_iter()
                            .flatten()
                            .find(|m| self.member_available(m))
                            .or_else(|| {
                                child.members.iter().find(|m| {
                                    self.member_available(m)
                                        && !self.is_empty_child_group_reject(m, visited, true)
                                })
                            })
                            .or_else(|| child.members.iter().find(|m| self.member_available(m)));
                        if let Some(branch) = chosen {
                            self.collect_recovery_targets(branch, child_url, visited, out);
                        }
                    } else {
                        for sub in &child.members {
                            self.collect_recovery_targets(sub, child_url, visited, out);
                        }
                    }
                }
                visited.remove(name);
            }
            GroupMember::Endpoint(_) | GroupMember::Proxy | GroupMember::Reject => {}
        }
    }

    /// Returns a health-independent signature of configured leaf targets reachable from
    /// `group_name`, pairing each `(endpoint_id, test_url)` with its transport fingerprint.
    pub fn group_schedule_signature(&self, group_name: &str) -> Vec<(String, String, String)> {
        let Some(group) = self.groups.get(group_name) else {
            return Vec::new();
        };
        let url = effective_test_url(group, None).unwrap_or(DEFAULT_TEST_URL);
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut visited = BTreeSet::new();
        visited.insert(group.name.clone());
        for member in &group.members {
            self.collect_recovery_targets(member, url, &mut visited, &mut seen);
        }
        seen.into_iter()
            .map(|(id, target_url)| {
                let fp = self
                    .endpoint_fingerprints
                    .get(&id)
                    .cloned()
                    .unwrap_or_default();
                (id, target_url, fp)
            })
            .collect()
    }

    pub fn probe_targets(&self) -> Vec<ProbeTarget> {
        let mut merged: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
        for spec in self.group_probe_specs() {
            for target in self.direct_probe_targets_for_group(&spec.group_name) {
                merged
                    .entry((target.endpoint_id, target.url))
                    .and_modify(|(interval, timeout)| {
                        *interval = (*interval).min(target.interval_secs);
                        *timeout = (*timeout).max(target.timeout_ms);
                    })
                    .or_insert((target.interval_secs, target.timeout_ms));
            }
        }
        merged
            .into_iter()
            .map(
                |((endpoint_id, url), (interval_secs, timeout_ms))| ProbeTarget {
                    endpoint_fingerprint: self
                        .endpoint_fingerprints
                        .get(&endpoint_id)
                        .cloned()
                        .unwrap_or_default(),
                    endpoint_id,
                    url,
                    interval_secs,
                    timeout_ms,
                },
            )
            .collect()
    }
}
