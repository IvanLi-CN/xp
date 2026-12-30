//! Lock-aware member selection and lock-bypassing dry-run evaluation for policy groups.

use super::{CompiledGroup, CompiledGroups, GroupMember, GroupType, effective_test_url};
use crate::routing::{PolicyTarget, ResolvedTarget};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

impl CompiledGroups {
    /// Side-effect-free lookup of the member currently chosen by a policy group.
    pub(crate) fn chosen_member_readonly(&self, name: &str) -> Option<GroupMember> {
        let group = self.groups.get(name)?;
        self.choose_member_mode(group, None, false, true)
    }

    /// Side-effect-free lookup of the member a group would pick ignoring all locks.
    pub(crate) fn chosen_member_dry_run_readonly(&self, name: &str) -> Option<GroupMember> {
        let group = self.groups.get(name)?;
        self.choose_member_mode(group, None, false, false)
    }

    /// Resolves `target` ignoring every group lock so locked dynamic groups keep evaluating
    /// true unlocked fallback and url-test semantics in dry-run mode.
    pub fn resolve_target_dry_run_readonly(&self, target: &PolicyTarget) -> ResolvedTarget {
        let mut visited = BTreeSet::new();
        match target {
            PolicyTarget::Direct => ResolvedTarget::Direct,
            PolicyTarget::Proxy => ResolvedTarget::Proxy,
            PolicyTarget::Reject => ResolvedTarget::Reject,
            PolicyTarget::Endpoint(id) => ResolvedTarget::Endpoint(id.clone()),
            PolicyTarget::Group(name) => {
                self.resolve_group_mode(name, &mut visited, false, None, false)
            }
        }
    }

    /// Updates dry-run `url-test` tolerance baseline without altering live `group.current`.
    pub(crate) fn advance_dry_run_url_test(&self, group_name: &str) {
        let Some(group) = self.groups.get(group_name) else {
            return;
        };
        if group.kind != GroupType::UrlTest {
            return;
        }
        let mut visited = BTreeSet::new();
        visited.insert(group.name.clone());
        let _ = self.choose_member_inner(group, None, &mut visited, true, false);
    }

    /// Resolves `target` without side effects and reports whether the chosen path crossed a lock.
    pub(crate) fn resolve_target_readonly_with_lock(
        &self,
        target: &PolicyTarget,
    ) -> (ResolvedTarget, bool) {
        let mut visited = BTreeSet::new();
        match target {
            PolicyTarget::Direct => (ResolvedTarget::Direct, false),
            PolicyTarget::Proxy => (ResolvedTarget::Proxy, false),
            PolicyTarget::Reject => (ResolvedTarget::Reject, false),
            PolicyTarget::Endpoint(id) => (ResolvedTarget::Endpoint(id.clone()), false),
            PolicyTarget::Group(name) => {
                self.resolve_group_mode_with_lock(name, &mut visited, false, None, true)
            }
        }
    }

    /// Returns whether the active lock-respecting path hits a locked group whose locked
    /// member is unavailable (fail-closed `Reject`, distinct from explicit `REJECT`).
    pub(crate) fn target_blocked_by_unavailable_lock(&self, target: &PolicyTarget) -> bool {
        let PolicyTarget::Group(name) = target else {
            return false;
        };
        let mut visited = BTreeSet::new();
        self.group_path_has_unavailable_lock(name, &mut visited, None)
    }

    fn group_path_has_unavailable_lock(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        inherited_url: Option<&str>,
    ) -> bool {
        if !visited.insert(name.to_owned()) {
            return false;
        }
        let result = self.groups.get(name).is_some_and(|group| {
            let effective_url = effective_test_url(group, inherited_url);
            if let Some(locked) = &group.locked {
                if !self.member_available(locked) {
                    return true;
                }
                return match locked {
                    GroupMember::Group(child) => {
                        self.group_path_has_unavailable_lock(child, visited, effective_url)
                    }
                    _ => false,
                };
            }
            match self.choose_member_mode(group, inherited_url, false, true) {
                Some(GroupMember::Group(child)) => {
                    self.group_path_has_unavailable_lock(&child, visited, effective_url)
                }
                _ => false,
            }
        });
        visited.remove(name);
        result
    }

    /// Collects endpoint ids reachable from `target` while following only locked branches.
    pub(crate) fn collect_effective_endpoints(
        &self,
        target: &PolicyTarget,
        out: &mut BTreeSet<String>,
    ) {
        let mut visited = BTreeSet::new();
        self.collect_effective_endpoints_inner(target, &mut visited, out);
    }

    fn collect_effective_endpoints_inner(
        &self,
        target: &PolicyTarget,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        match target {
            PolicyTarget::Endpoint(id) => {
                out.insert(id.clone());
            }
            PolicyTarget::Direct | PolicyTarget::Proxy | PolicyTarget::Reject => {}
            PolicyTarget::Group(name) => {
                if !visited.insert(name.clone()) {
                    return;
                }
                if let Some(group) = self.groups.get(name) {
                    let mut visit_member = |member: &GroupMember| match member {
                        GroupMember::Endpoint(id) => {
                            out.insert(id.clone());
                        }
                        GroupMember::Group(child) => self.collect_effective_endpoints_inner(
                            &PolicyTarget::Group(child.clone()),
                            visited,
                            out,
                        ),
                        GroupMember::Direct | GroupMember::Proxy | GroupMember::Reject => {}
                    };
                    if let Some(locked) = &group.locked {
                        visit_member(locked);
                    } else {
                        for member in &group.members {
                            visit_member(member);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn resolve_group_mode(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        advance: bool,
        inherited_url: Option<&str>,
        respect_locks: bool,
    ) -> ResolvedTarget {
        self.resolve_group_mode_with_lock(name, visited, advance, inherited_url, respect_locks)
            .0
    }

    fn resolve_group_mode_with_lock(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        advance: bool,
        inherited_url: Option<&str>,
        respect_locks: bool,
    ) -> (ResolvedTarget, bool) {
        if !visited.insert(name.to_owned()) {
            return (ResolvedTarget::Reject, false);
        }
        let Some(group) = self.groups.get(name) else {
            return (ResolvedTarget::Reject, false);
        };
        let effective_url = effective_test_url(group, inherited_url);
        let hit_lock = respect_locks && group.locked.is_some();
        let member = self.choose_member_mode(group, inherited_url, advance, respect_locks);
        let result = match member {
            Some(GroupMember::Direct) => (ResolvedTarget::Direct, hit_lock),
            Some(GroupMember::Proxy) => (ResolvedTarget::Proxy, hit_lock),
            Some(GroupMember::Reject) => (ResolvedTarget::Reject, hit_lock),
            Some(GroupMember::Endpoint(id)) => (ResolvedTarget::Endpoint(id.clone()), hit_lock),
            Some(GroupMember::Group(child)) => {
                let (resolved, child_locked) = self.resolve_group_mode_with_lock(
                    child.as_str(),
                    visited,
                    advance,
                    effective_url,
                    respect_locks,
                );
                (resolved, hit_lock || child_locked)
            }
            None => (ResolvedTarget::Reject, hit_lock),
        };
        visited.remove(name);
        result
    }

    pub(super) fn choose_member(
        &self,
        group: &CompiledGroup,
        inherited_url: Option<&str>,
        advance: bool,
    ) -> Option<GroupMember> {
        self.choose_member_mode(group, inherited_url, advance, true)
    }

    pub(super) fn choose_member_mode(
        &self,
        group: &CompiledGroup,
        inherited_url: Option<&str>,
        advance: bool,
        respect_locks: bool,
    ) -> Option<GroupMember> {
        let mut visited = BTreeSet::new();
        visited.insert(group.name.clone());
        self.choose_member_inner(group, inherited_url, &mut visited, advance, respect_locks)
    }

    pub(super) fn member_available(&self, member: &GroupMember) -> bool {
        let mut visited = BTreeSet::new();
        self.member_available_inner(member, &mut visited)
    }

    fn member_available_inner(&self, member: &GroupMember, visited: &mut BTreeSet<String>) -> bool {
        match member {
            GroupMember::Endpoint(id) => !self.unavailable.contains(id),
            GroupMember::Group(name) => {
                if !visited.insert(name.clone()) {
                    return false;
                }
                let available = self.groups.get(name).is_some_and(|group| {
                    group
                        .members
                        .iter()
                        .any(|member| self.member_available_inner(member, visited))
                });
                visited.remove(name);
                available
            }
            GroupMember::Direct | GroupMember::Proxy | GroupMember::Reject => true,
        }
    }

    /// Returns whether `target` can still reach `DIRECT` while respecting locks.
    pub(crate) fn can_reach_direct(&self, target: &PolicyTarget) -> bool {
        let mut visited = BTreeSet::new();
        self.target_can_reach_direct(target, &mut visited)
    }

    fn target_can_reach_direct(
        &self,
        target: &PolicyTarget,
        visited: &mut BTreeSet<String>,
    ) -> bool {
        match target {
            PolicyTarget::Direct => true,
            PolicyTarget::Proxy | PolicyTarget::Reject | PolicyTarget::Endpoint(_) => false,
            PolicyTarget::Group(name) => {
                if !visited.insert(name.clone()) {
                    return false;
                }
                let result = self.groups.get(name).is_some_and(|group| {
                    let check_member =
                        |member: &GroupMember, visited: &mut BTreeSet<String>| match member {
                            GroupMember::Direct => true,
                            GroupMember::Group(child) => self.target_can_reach_direct(
                                &PolicyTarget::Group(child.clone()),
                                visited,
                            ),
                            GroupMember::Endpoint(_) | GroupMember::Proxy | GroupMember::Reject => {
                                false
                            }
                        };
                    if let Some(locked) = &group.locked {
                        return check_member(locked, visited);
                    }
                    group
                        .members
                        .iter()
                        .any(|member| check_member(member, visited))
                });
                visited.remove(name);
                result
            }
        }
    }

    pub(super) fn is_empty_child_group_reject(
        &self,
        member: &GroupMember,
        visited: &mut BTreeSet<String>,
        respect_locks: bool,
    ) -> bool {
        match member {
            GroupMember::Group(child) => {
                self.resolve_group_mode(child.as_str(), visited, false, None, respect_locks)
                    == ResolvedTarget::Reject
            }
            _ => false,
        }
    }

    pub(super) fn choose_member_inner(
        &self,
        group: &CompiledGroup,
        inherited_url: Option<&str>,
        visited: &mut BTreeSet<String>,
        advance: bool,
        respect_locks: bool,
    ) -> Option<GroupMember> {
        if respect_locks && let Some(locked) = &group.locked {
            if self.member_available(locked) {
                return Some(locked.clone());
            }
            return Some(GroupMember::Reject);
        }
        let available: Vec<&GroupMember> = group
            .members
            .iter()
            .filter(|member| self.member_available(member))
            .collect();
        if available.is_empty() {
            return None;
        }
        let effective_url = effective_test_url(group, inherited_url);
        let first_non_empty_reject = |visited: &mut BTreeSet<String>| {
            available
                .iter()
                .copied()
                .find(|member| !self.is_empty_child_group_reject(member, visited, respect_locks))
                .cloned()
                .or_else(|| available.first().map(|member| (*member).clone()))
        };
        match group.kind {
            GroupType::Select | GroupType::Relay => {
                [group.selected.as_ref(), group.default_selected.as_ref()]
                    .into_iter()
                    .flatten()
                    .find(|member| self.member_available(member))
                    .cloned()
                    .or_else(|| first_non_empty_reject(visited))
            }
            GroupType::Fallback => {
                for member in &available {
                    if self.member_healthy_mode(member, effective_url, visited, respect_locks) {
                        return Some((*member).clone());
                    }
                }
                first_non_empty_reject(visited)
            }
            GroupType::UrlTest => self.choose_url_test(
                group,
                &available,
                effective_url,
                visited,
                advance,
                respect_locks,
                &first_non_empty_reject,
            ),
            GroupType::LoadBalance => {
                let healthy: Vec<&GroupMember> = available
                    .iter()
                    .copied()
                    .filter(|member| {
                        self.member_healthy_mode(member, effective_url, visited, respect_locks)
                    })
                    .collect();
                let candidates = if healthy.is_empty() {
                    available
                } else {
                    healthy
                };
                let index = if advance && respect_locks {
                    group.load_counter.fetch_add(1, Ordering::Relaxed)
                } else {
                    0
                } % candidates.len();
                candidates.get(index).map(|member| (*member).clone())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn choose_url_test(
        &self,
        group: &CompiledGroup,
        available: &[&GroupMember],
        effective_url: Option<&str>,
        visited: &mut BTreeSet<String>,
        advance: bool,
        respect_locks: bool,
        first_non_empty_reject: &dyn Fn(&mut BTreeSet<String>) -> Option<GroupMember>,
    ) -> Option<GroupMember> {
        let mut best: Option<(u64, &GroupMember)> = None;
        for member in available {
            if let Some(latency) =
                self.member_latency(member, effective_url, visited, respect_locks)
                && best.is_none_or(|(current, _)| latency < current)
            {
                best = Some((latency, member));
            }
        }
        let current = if respect_locks {
            group.current.lock().expect("group current").clone()
        } else {
            group
                .dry_run_current
                .lock()
                .expect("group dry_run_current")
                .clone()
                .or_else(|| group.current.lock().expect("group current").clone())
        };
        let Some((best_latency, best_member)) = best else {
            return current
                .filter(|member| self.member_available(member))
                .or_else(|| first_non_empty_reject(visited));
        };
        let chosen = if let Some(tolerance) = group.tolerance
            && let Some(current) = current.as_ref()
            && self.member_available(current)
            && let Some(latency) =
                self.member_latency(current, effective_url, visited, respect_locks)
            && latency <= best_latency.saturating_add(u64::from(tolerance))
        {
            current.clone()
        } else {
            (*best_member).clone()
        };
        if advance {
            let slot = if respect_locks {
                &group.current
            } else {
                &group.dry_run_current
            };
            *slot.lock().expect("group current slot") = Some(chosen.clone());
        }
        Some(chosen)
    }

    pub(super) fn member_healthy_mode(
        &self,
        member: &GroupMember,
        test_url: Option<&str>,
        visited: &mut BTreeSet<String>,
        respect_locks: bool,
    ) -> bool {
        if !self.member_available(member) {
            return false;
        }
        match member {
            GroupMember::Direct => self
                .health
                .alive_for_url(super::policy_probe::DIRECT_PROBE_ID, test_url),
            GroupMember::Proxy => true,
            GroupMember::Reject => false,
            GroupMember::Endpoint(id) => self.health.alive_for_url(id, test_url),
            GroupMember::Group(name) => {
                if !visited.insert(name.clone()) {
                    return false;
                }
                let result = self.groups.get(name).is_some_and(|group| {
                    let effective = effective_test_url(group, test_url);
                    self.choose_member_inner(group, effective, visited, false, respect_locks)
                        .is_some_and(|chosen| {
                            self.member_healthy_mode(&chosen, effective, visited, respect_locks)
                        })
                });
                visited.remove(name);
                result
            }
        }
    }

    fn member_latency(
        &self,
        member: &GroupMember,
        test_url: Option<&str>,
        visited: &mut BTreeSet<String>,
        respect_locks: bool,
    ) -> Option<u64> {
        if !self.member_available(member) {
            return None;
        }
        match member {
            GroupMember::Direct => self
                .health
                .endpoint(super::policy_probe::DIRECT_PROBE_ID, test_url)
                .filter(|health| health.healthy)
                .map(|health| health.latency_ms),
            GroupMember::Proxy | GroupMember::Reject => None,
            GroupMember::Endpoint(id) => self
                .health
                .endpoint(id, test_url)
                .filter(|health| health.healthy)
                .map(|health| health.latency_ms),
            GroupMember::Group(name) => {
                if !visited.insert(name.clone()) {
                    return None;
                }
                let result = self.groups.get(name).and_then(|group| {
                    let effective = effective_test_url(group, test_url);
                    let chosen =
                        self.choose_member_inner(group, effective, visited, false, respect_locks)?;
                    self.member_latency(&chosen, effective, visited, respect_locks)
                });
                visited.remove(name);
                result
            }
        }
    }
}
