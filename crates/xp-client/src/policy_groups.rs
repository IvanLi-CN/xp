//! Mihomo-style policy groups: ordered members, manual selection, and group resolution.
//!
//! A rule names a group; resolving that name walks the group graph until it reaches an endpoint,
//! `DIRECT` or `REJECT`. The built-in `GLOBAL` group holds every endpoint and user group, which
//! is what the `global` mode dials.

use crate::routing::{PolicyTarget, ResolvedTarget};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[path = "policy_probe.rs"]
mod policy_probe;
pub use policy_probe::ProbeTarget;

#[derive(Debug, Clone, Hash, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyGroup {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: GroupType,
    #[serde(default)]
    pub proxies: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(
        default,
        alias = "default-selected",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_selected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    #[serde(default)]
    pub lazy: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub disable_udp: bool,
}

#[derive(Debug, Clone, Copy, Hash, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum GroupType {
    Select,
    UrlTest,
    Fallback,
    LoadBalance,
    Relay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEndpoint {
    pub id: String,
    pub name: String,
}

pub struct PolicyContext<'a> {
    pub endpoints: &'a [PolicyEndpoint],
    pub selected_endpoint: Option<&'a str>,
    pub legacy_server: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupMember {
    Direct,
    Proxy,
    Reject,
    Endpoint(String),
    Group(String),
}

#[derive(Debug, Clone)]
pub struct CompiledGroup {
    pub name: String,
    pub kind: GroupType,
    pub members: Vec<GroupMember>,
    pub selected: Option<GroupMember>,
    pub default_selected: Option<GroupMember>,
    current: Arc<Mutex<Option<GroupMember>>>,
    pub url: Option<String>,
    pub interval: Option<u64>,
    pub tolerance: Option<u32>,
    pub timeout: Option<u64>,
    pub strategy: Option<String>,
    pub lazy: bool,
    load_counter: Arc<AtomicUsize>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EndpointHealth {
    pub healthy: bool,
    pub latency_ms: u64,
}

/// Latest probe results keyed by `(endpoint id, test url)`. The core's health task writes;
/// group selection reads on each flow, so a dead member leaves rotation without a config
/// reload. Groups with different test URLs therefore keep independent health state.
#[derive(Debug, Default)]
pub struct HealthRegistry {
    endpoints: Mutex<BTreeMap<String, BTreeMap<String, EndpointHealth>>>,
}

impl HealthRegistry {
    pub fn record(&self, endpoint_id: &str, url: &str, healthy: bool, latency_ms: u64) {
        self.endpoints
            .lock()
            .expect("health registry")
            .entry(endpoint_id.to_owned())
            .or_default()
            .insert(
                url.to_owned(),
                EndpointHealth {
                    healthy,
                    latency_ms,
                },
            );
    }

    pub fn endpoint(&self, endpoint_id: &str, url: Option<&str>) -> Option<EndpointHealth> {
        let url = url?;
        self.endpoints
            .lock()
            .expect("health registry")
            .get(endpoint_id)?
            .get(url)
            .copied()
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
        Self {
            endpoints: Mutex::new(endpoints),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompiledGroups {
    groups: BTreeMap<String, CompiledGroup>,
    endpoint_ids: BTreeMap<String, String>,
    endpoint_fingerprints: BTreeMap<String, String>,
    health: Arc<HealthRegistry>,
    unavailable: BTreeSet<String>,
}

impl CompiledGroups {
    pub fn compile(
        configs: &[ProxyGroup],
        selections: &BTreeMap<String, String>,
        context: PolicyContext<'_>,
    ) -> Result<Self> {
        let endpoint_ids = endpoint_index(context.endpoints)?;
        let group_names = collect_group_names(configs)?;
        for name in &group_names {
            if endpoint_ids.contains_key(name) {
                bail!("proxy group '{name}' collides with an endpoint name or id");
            }
        }
        validate_cycles(configs, &group_names)?;
        let mut groups = BTreeMap::new();
        for config in configs {
            let compiled = compile_group(config, selections, &group_names, &endpoint_ids)?;
            groups.insert(config.name.clone(), compiled);
        }
        let global = compile_global(configs, selections, &groups, context, &endpoint_ids)?;
        groups.insert("GLOBAL".to_owned(), global);
        Ok(Self {
            groups,
            endpoint_ids,
            endpoint_fingerprints: BTreeMap::new(),
            health: Arc::new(HealthRegistry::default()),
            unavailable: BTreeSet::new(),
        })
    }

    /// Endpoints whose transport pool could not be built are skipped instead of being
    /// selected later as a dead member.
    pub fn exclude_unavailable(&mut self, unavailable: &BTreeSet<String>) {
        self.unavailable = unavailable.clone();
    }

    pub fn lookup(&self, raw: &str) -> Option<PolicyTarget> {
        if self.groups.contains_key(raw) {
            return Some(PolicyTarget::Group(raw.to_owned()));
        }
        self.endpoint_ids
            .get(raw)
            .map(|id| PolicyTarget::Endpoint(id.clone()))
    }

    pub fn groups(&self) -> &BTreeMap<String, CompiledGroup> {
        &self.groups
    }

    pub fn health(&self) -> Arc<HealthRegistry> {
        Arc::clone(&self.health)
    }

    pub fn set_endpoint_fingerprints(&mut self, fingerprints: BTreeMap<String, String>) {
        self.endpoint_fingerprints = fingerprints;
    }

    /// Adopts the previous generation's health records so a rule-only activation does not
    /// forget which members were reachable a moment ago.
    pub fn adopt_health(&mut self, health: Arc<HealthRegistry>) {
        self.health = health;
    }

    pub fn resolve_target(&self, target: &PolicyTarget) -> ResolvedTarget {
        let mut visited = BTreeSet::new();
        self.resolve_inner(target, &mut visited, true)
    }

    /// Side-effect-free resolution for DNS endpoint inspection and snapshot keys. A
    /// `load-balance` group reports its first candidate without advancing the rotation, so
    /// the DNS upstream stays stable across flows.
    pub fn resolve_target_readonly(&self, target: &PolicyTarget) -> ResolvedTarget {
        let mut visited = BTreeSet::new();
        self.resolve_inner(target, &mut visited, false)
    }

    pub fn requires_proxy(&self, target: &PolicyTarget) -> bool {
        let mut visited = BTreeSet::new();
        self.needs_proxy(target, &mut visited)
    }

    /// Whether resolving `target` can select the legacy `PROXY` alias rather than a concrete
    /// endpoint. Global mode only needs the legacy selected endpoint when this is true.
    pub fn can_select_proxy(&self, target: &PolicyTarget) -> bool {
        let mut visited = BTreeSet::new();
        self.can_select_proxy_inner(target, &mut visited)
    }

    fn can_select_proxy_inner(
        &self,
        target: &PolicyTarget,
        visited: &mut BTreeSet<String>,
    ) -> bool {
        match target {
            PolicyTarget::Proxy => true,
            PolicyTarget::Direct | PolicyTarget::Reject | PolicyTarget::Endpoint(_) => false,
            PolicyTarget::Group(name) => {
                if !visited.insert(name.clone()) {
                    return false;
                }
                let result = self.groups.get(name).is_some_and(|group| match group.kind {
                    GroupType::Select | GroupType::Relay => self
                        .choose_member(group, None, false)
                        .is_some_and(|member| self.member_can_select_proxy(&member, visited)),
                    GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance => group
                        .members
                        .iter()
                        .any(|member| self.member_can_select_proxy(member, visited)),
                });
                visited.remove(name);
                result
            }
        }
    }

    fn member_can_select_proxy(
        &self,
        member: &GroupMember,
        visited: &mut BTreeSet<String>,
    ) -> bool {
        match member {
            GroupMember::Proxy => true,
            GroupMember::Group(name) => {
                self.can_select_proxy_inner(&PolicyTarget::Group(name.clone()), visited)
            }
            GroupMember::Direct | GroupMember::Reject | GroupMember::Endpoint(_) => false,
        }
    }

    pub fn collect_endpoints(&self, target: &PolicyTarget, out: &mut BTreeSet<String>) {
        let mut visited = BTreeSet::new();
        self.collect_inner(target, &mut visited, out);
    }

    /// Endpoints that can actually be dialled by `target`: select/relay resolve to their
    /// current member, while dynamic groups may dial any member.
    pub fn collect_dialed(&self, target: &PolicyTarget, out: &mut BTreeSet<String>) {
        let mut visited = BTreeSet::new();
        self.collect_dialed_inner(target, &mut visited, out);
    }

    /// Explicit endpoint targets. Resolution failures for these are fatal; members reached
    /// through a policy group may be skipped because the group falls back.
    pub fn collect_required(&self, target: &PolicyTarget, out: &mut BTreeSet<String>) {
        self.collect_required_inner(target, out);
    }

    fn resolve_inner(
        &self,
        target: &PolicyTarget,
        visited: &mut BTreeSet<String>,
        advance: bool,
    ) -> ResolvedTarget {
        match target {
            PolicyTarget::Direct => ResolvedTarget::Direct,
            PolicyTarget::Proxy => ResolvedTarget::Proxy,
            PolicyTarget::Reject => ResolvedTarget::Reject,
            PolicyTarget::Endpoint(id) => ResolvedTarget::Endpoint(id.clone()),
            PolicyTarget::Group(name) => self.resolve_group(name, visited, advance, None),
        }
    }

    fn resolve_group(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        advance: bool,
        inherited_url: Option<&str>,
    ) -> ResolvedTarget {
        if !visited.insert(name.to_owned()) {
            return ResolvedTarget::Reject;
        }
        let Some(group) = self.groups.get(name) else {
            return ResolvedTarget::Reject;
        };
        let effective_url = effective_test_url(group, inherited_url);
        let member = self.choose_member(group, inherited_url, advance);
        let resolved = match member {
            Some(GroupMember::Direct) => ResolvedTarget::Direct,
            Some(GroupMember::Proxy) => ResolvedTarget::Proxy,
            Some(GroupMember::Reject) => ResolvedTarget::Reject,
            Some(GroupMember::Endpoint(id)) => ResolvedTarget::Endpoint(id.clone()),
            Some(GroupMember::Group(child)) => {
                self.resolve_group(child.as_str(), visited, advance, effective_url)
            }
            None => ResolvedTarget::Reject,
        };
        visited.remove(name);
        resolved
    }

    fn needs_proxy(&self, target: &PolicyTarget, visited: &mut BTreeSet<String>) -> bool {
        match target {
            PolicyTarget::Direct | PolicyTarget::Reject => false,
            PolicyTarget::Proxy | PolicyTarget::Endpoint(_) => true,
            PolicyTarget::Group(name) => self.group_needs_proxy(name, visited),
        }
    }

    fn group_needs_proxy(&self, name: &str, visited: &mut BTreeSet<String>) -> bool {
        if !visited.insert(name.to_owned()) {
            return false;
        }
        let Some(group) = self.groups.get(name) else {
            return false;
        };
        let result = match group.kind {
            GroupType::Select => self
                .choose_member(group, None, false)
                .is_some_and(|member| self.member_needs_proxy(&member, visited)),
            // A dynamic group's choice depends on live health. Assume any member may be
            // selected so the pool set is built before the first probe has run.
            GroupType::UrlTest
            | GroupType::Fallback
            | GroupType::LoadBalance
            | GroupType::Relay => group
                .members
                .iter()
                .any(|member| self.member_needs_proxy(member, visited)),
        };
        visited.remove(name);
        result
    }

    fn member_needs_proxy(&self, member: &GroupMember, visited: &mut BTreeSet<String>) -> bool {
        match member {
            GroupMember::Direct | GroupMember::Reject => false,
            GroupMember::Proxy | GroupMember::Endpoint(_) => true,
            GroupMember::Group(name) => self.group_needs_proxy(name, visited),
        }
    }

    fn collect_inner(
        &self,
        target: &PolicyTarget,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        match target {
            PolicyTarget::Direct | PolicyTarget::Proxy | PolicyTarget::Reject => {}
            PolicyTarget::Endpoint(id) => {
                out.insert(id.clone());
            }
            PolicyTarget::Group(name) => self.collect_group(name, visited, out),
        }
    }

    fn collect_dialed_inner(
        &self,
        target: &PolicyTarget,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        match target {
            PolicyTarget::Direct | PolicyTarget::Proxy | PolicyTarget::Reject => {}
            PolicyTarget::Endpoint(id) => {
                out.insert(id.clone());
            }
            PolicyTarget::Group(name) => self.collect_dialed_group(name, visited, out),
        }
    }

    fn collect_dialed_group(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        if !visited.insert(name.to_owned()) {
            return;
        }
        if let Some(group) = self.groups.get(name) {
            match group.kind {
                GroupType::Select | GroupType::Relay => {
                    // A select member can be skipped when its pool cannot be built; the
                    // runtime then falls back to another available member, so every
                    // fallback-eligible endpoint needs a pool.
                    for member in &group.members {
                        self.collect_dialed_member(member, visited, out);
                    }
                }
                GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance => {
                    for member in &group.members {
                        self.collect_dialed_member(member, visited, out);
                    }
                }
            }
        }
        visited.remove(name);
    }

    fn collect_dialed_member(
        &self,
        member: &GroupMember,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        match member {
            GroupMember::Direct | GroupMember::Proxy | GroupMember::Reject => {}
            GroupMember::Endpoint(id) => {
                out.insert(id.clone());
            }
            GroupMember::Group(name) => self.collect_dialed_group(name, visited, out),
        }
    }

    fn collect_required_inner(&self, target: &PolicyTarget, out: &mut BTreeSet<String>) {
        match target {
            PolicyTarget::Direct | PolicyTarget::Proxy | PolicyTarget::Reject => {}
            PolicyTarget::Endpoint(id) => {
                out.insert(id.clone());
            }
            PolicyTarget::Group(_) => {}
        }
    }

    fn collect_group(
        &self,
        name: &str,
        visited: &mut BTreeSet<String>,
        out: &mut BTreeSet<String>,
    ) {
        if !visited.insert(name.to_owned()) {
            return;
        }
        let Some(group) = self.groups.get(name) else {
            return;
        };
        for member in &group.members {
            match member {
                GroupMember::Direct | GroupMember::Proxy | GroupMember::Reject => {}
                GroupMember::Endpoint(id) => {
                    out.insert(id.clone());
                }
                GroupMember::Group(child) => self.collect_group(child, visited, out),
            }
        }
    }
}

pub(crate) fn is_reserved_target_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_uppercase().as_str(),
        "GLOBAL" | "DIRECT" | "REJECT" | "REJECT-DROP" | "PROXY"
    )
}

pub(crate) fn is_reserved_group_name(name: &str) -> bool {
    matches!(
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

fn uses_test_url(kind: GroupType) -> bool {
    matches!(
        kind,
        GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance
    )
}

fn effective_test_url<'a>(group: &'a CompiledGroup, inherited: Option<&'a str>) -> Option<&'a str> {
    if uses_test_url(group.kind) {
        group.url.as_deref().or(inherited)
    } else {
        inherited
    }
}

fn endpoint_index(endpoints: &[PolicyEndpoint]) -> Result<BTreeMap<String, String>> {
    let mut ids = BTreeSet::new();
    for endpoint in endpoints {
        if endpoint.id.trim().is_empty() || endpoint.name.trim().is_empty() {
            bail!("endpoint has an empty id or name");
        }
        if !ids.insert(endpoint.id.as_str()) {
            bail!("duplicate endpoint id '{}'", endpoint.id);
        }
        if is_reserved_target_name(&endpoint.id) || is_reserved_target_name(&endpoint.name) {
            let key = if is_reserved_target_name(&endpoint.id) {
                &endpoint.id
            } else {
                &endpoint.name
            };
            bail!(
                "endpoint '{}' uses reserved target name '{key}'",
                endpoint.name
            );
        }
    }
    let mut index = BTreeMap::new();
    for endpoint in endpoints {
        if endpoint.name != endpoint.id {
            if ids.contains(endpoint.name.as_str()) {
                bail!(
                    "endpoint name '{}' collides with another endpoint id",
                    endpoint.name
                );
            }
            // Duplicate display names are allowed; the id is the unique identity. Keep the
            // first name mapping so group references by name remain deterministic.
            index
                .entry(endpoint.name.clone())
                .or_insert_with(|| endpoint.id.clone());
        }
        index.insert(endpoint.id.clone(), endpoint.id.clone());
    }
    Ok(index)
}

fn collect_group_names(configs: &[ProxyGroup]) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for group in configs {
        let name = group.name.trim();
        if name.is_empty() {
            bail!("proxy group name is empty");
        }
        if name != group.name {
            bail!(
                "proxy group name '{}' has leading or trailing whitespace",
                group.name
            );
        }
        if is_reserved_group_name(name) {
            bail!("proxy group name '{name}' is reserved");
        }
        if !names.insert(name.to_owned()) {
            bail!("duplicate proxy group '{name}'");
        }
    }
    Ok(names)
}

fn validate_cycles(configs: &[ProxyGroup], names: &BTreeSet<String>) -> Result<()> {
    let mut edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for group in configs {
        let mut children = Vec::new();
        for raw in &group.proxies {
            let member = raw.trim();
            if names.contains(member) && member != group.name {
                children.push(member);
            } else if member == group.name {
                bail!("proxy group '{}' references itself", group.name);
            }
        }
        edges.insert(group.name.as_str(), children);
    }
    let mut visiting = BTreeSet::new();
    let mut done = BTreeSet::new();
    for name in names {
        visit_group(name, &edges, &mut visiting, &mut done)?;
    }
    Ok(())
}

fn visit_group<'a>(
    name: &'a str,
    edges: &BTreeMap<&'a str, Vec<&'a str>>,
    visiting: &mut BTreeSet<&'a str>,
    done: &mut BTreeSet<&'a str>,
) -> Result<()> {
    if done.contains(name) {
        return Ok(());
    }
    if !visiting.insert(name) {
        bail!("proxy group cycle involving '{name}'");
    }
    if let Some(children) = edges.get(name) {
        for child in children {
            visit_group(child, edges, visiting, done)?;
        }
    }
    visiting.remove(name);
    done.insert(name);
    Ok(())
}

fn compile_group(
    config: &ProxyGroup,
    selections: &BTreeMap<String, String>,
    group_names: &BTreeSet<String>,
    endpoint_ids: &BTreeMap<String, String>,
) -> Result<CompiledGroup> {
    if config.kind == GroupType::Relay {
        bail!(
            "proxy group '{}' uses relay, which is not supported by xp-client",
            config.name
        );
    }
    if config.proxies.is_empty() {
        bail!("proxy group '{}' has no members", config.name);
    }
    let mut members = Vec::with_capacity(config.proxies.len());
    for raw in &config.proxies {
        members.push(resolve_member(
            raw,
            &config.name,
            group_names,
            endpoint_ids,
        )?);
    }
    let default_selected = match &config.default_selected {
        Some(raw) => {
            let member = resolve_member(raw, &config.name, group_names, endpoint_ids)?;
            ensure_member(&config.name, &members, &member)?;
            Some(member)
        }
        None => None,
    };
    let selected = match selections.get(&config.name) {
        Some(raw) => {
            let member = resolve_member(raw, &config.name, group_names, endpoint_ids)?;
            ensure_member(&config.name, &members, &member)?;
            Some(member)
        }
        None => default_selected
            .clone()
            .or_else(|| members.first().cloned()),
    };
    let strategy = config.strategy.clone();
    if config.kind == GroupType::LoadBalance
        && let Some(strategy) = &strategy
        && strategy != "round-robin"
    {
        bail!(
            "proxy group '{}' uses unsupported load-balance strategy '{strategy}'",
            config.name
        );
    }
    Ok(CompiledGroup {
        name: config.name.clone(),
        kind: config.kind,
        members,
        selected: selected.clone(),
        default_selected,
        current: Arc::new(Mutex::new(match config.kind {
            GroupType::Select | GroupType::Relay => selected.clone(),
            GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance => None,
        })),
        url: config.url.clone(),
        interval: config.interval,
        tolerance: config.tolerance,
        timeout: config.timeout,
        strategy,
        lazy: config.lazy,
        load_counter: Arc::new(AtomicUsize::new(0)),
    })
}

fn compile_global(
    configs: &[ProxyGroup],
    selections: &BTreeMap<String, String>,
    groups: &BTreeMap<String, CompiledGroup>,
    context: PolicyContext<'_>,
    endpoint_ids: &BTreeMap<String, String>,
) -> Result<CompiledGroup> {
    let mut members: Vec<GroupMember> = context
        .endpoints
        .iter()
        .map(|endpoint| GroupMember::Endpoint(endpoint.id.clone()))
        .collect();
    for config in configs {
        members.push(GroupMember::Group(config.name.clone()));
    }
    members.push(GroupMember::Direct);
    members.push(GroupMember::Reject);
    if context.legacy_server || (context.endpoints.is_empty() && configs.is_empty()) {
        members.push(GroupMember::Proxy);
    }
    let default_selected = context
        .selected_endpoint
        .and_then(|id| endpoint_ids.get(id).cloned())
        .map(GroupMember::Endpoint)
        .or_else(|| {
            if members.contains(&GroupMember::Proxy) {
                Some(GroupMember::Proxy)
            } else {
                members.first().cloned()
            }
        });
    let selected = match selections.get("GLOBAL") {
        Some(raw) => {
            let member = resolve_member(
                raw,
                "GLOBAL",
                &groups.keys().cloned().collect(),
                endpoint_ids,
            )?;
            ensure_member("GLOBAL", &members, &member)?;
            Some(member)
        }
        None => default_selected
            .clone()
            .or_else(|| members.first().cloned()),
    };
    Ok(CompiledGroup {
        name: "GLOBAL".to_owned(),
        kind: GroupType::Select,
        members,
        selected: selected.clone(),
        default_selected,
        current: Arc::new(Mutex::new(selected.clone())),
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        strategy: None,
        lazy: false,
        load_counter: Arc::new(AtomicUsize::new(0)),
    })
}

fn resolve_member(
    raw: &str,
    owner: &str,
    group_names: &BTreeSet<String>,
    endpoint_ids: &BTreeMap<String, String>,
) -> Result<GroupMember> {
    let value = raw.trim();
    if value.is_empty() {
        bail!("proxy group '{owner}' has an empty member");
    }
    if let Some(id) = endpoint_ids.get(value) {
        return Ok(GroupMember::Endpoint(id.clone()));
    }
    if group_names.contains(value) {
        return Ok(GroupMember::Group(value.to_owned()));
    }
    match value.to_ascii_uppercase().as_str() {
        "DIRECT" => Ok(GroupMember::Direct),
        "PROXY" => Ok(GroupMember::Proxy),
        "REJECT" | "REJECT-DROP" => Ok(GroupMember::Reject),
        _ => bail!("proxy group '{owner}' references unknown member '{value}'"),
    }
}

fn ensure_member(owner: &str, members: &[GroupMember], member: &GroupMember) -> Result<()> {
    if !members.contains(member) {
        bail!("proxy group '{owner}' selects a member outside its list");
    }
    Ok(())
}

impl CompiledGroups {
    fn choose_member(
        &self,
        group: &CompiledGroup,
        inherited_url: Option<&str>,
        advance: bool,
    ) -> Option<GroupMember> {
        let mut visited = BTreeSet::new();
        visited.insert(group.name.clone());
        self.choose_member_inner(group, inherited_url, &mut visited, advance)
    }

    fn member_available(&self, member: &GroupMember) -> bool {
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

    fn choose_member_inner(
        &self,
        group: &CompiledGroup,
        inherited_url: Option<&str>,
        visited: &mut BTreeSet<String>,
        advance: bool,
    ) -> Option<GroupMember> {
        let available: Vec<&GroupMember> = group
            .members
            .iter()
            .filter(|member| self.member_available(member))
            .collect();
        if available.is_empty() {
            return None;
        }
        let effective_url = effective_test_url(group, inherited_url);
        match group.kind {
            GroupType::Select | GroupType::Relay => {
                [group.selected.as_ref(), group.default_selected.as_ref()]
                    .into_iter()
                    .flatten()
                    .find(|member| self.member_available(member))
                    .cloned()
                    .or_else(|| available.first().map(|member| (*member).clone()))
            }
            GroupType::Fallback => {
                for member in &available {
                    if self.member_healthy(member, effective_url, visited) {
                        return Some((*member).clone());
                    }
                }
                available.first().map(|member| (*member).clone())
            }
            GroupType::UrlTest => {
                let mut best: Option<(u64, &GroupMember)> = None;
                for member in &available {
                    if let Some(latency) = self.member_latency(member, effective_url, visited)
                        && best.is_none_or(|(current, _)| latency < current)
                    {
                        best = Some((latency, member));
                    }
                }
                let current = group.current.lock().expect("group current").clone();
                let Some((best_latency, best_member)) = best else {
                    return current
                        .filter(|member| self.member_available(member))
                        .or_else(|| available.first().map(|member| (*member).clone()));
                };
                let chosen = if let Some(tolerance) = group.tolerance
                    && let Some(current) = current.as_ref()
                    && self.member_available(current)
                    && let Some(latency) = self.member_latency(current, effective_url, visited)
                    && latency <= best_latency.saturating_add(u64::from(tolerance))
                {
                    current.clone()
                } else {
                    (*best_member).clone()
                };
                if advance {
                    *group.current.lock().expect("group current") = Some(chosen.clone());
                }
                Some(chosen)
            }
            GroupType::LoadBalance => {
                let healthy: Vec<&GroupMember> = available
                    .iter()
                    .copied()
                    .filter(|member| self.member_healthy(member, effective_url, visited))
                    .collect();
                let candidates = if healthy.is_empty() {
                    available
                } else {
                    healthy
                };
                let index = if advance {
                    group.load_counter.fetch_add(1, Ordering::Relaxed)
                } else {
                    0
                } % candidates.len();
                candidates.get(index).map(|member| (*member).clone())
            }
        }
    }

    fn member_healthy(
        &self,
        member: &GroupMember,
        test_url: Option<&str>,
        visited: &mut BTreeSet<String>,
    ) -> bool {
        if !self.member_available(member) {
            return false;
        }
        match member {
            GroupMember::Direct | GroupMember::Proxy => true,
            GroupMember::Reject => false,
            GroupMember::Endpoint(id) => self
                .health
                .endpoint(id, test_url)
                .is_some_and(|health| health.healthy),
            GroupMember::Group(name) => {
                if !visited.insert(name.clone()) {
                    return false;
                }
                let result = self.groups.get(name).is_some_and(|group| {
                    let effective = effective_test_url(group, test_url);
                    self.choose_member_inner(group, effective, visited, false)
                        .is_some_and(|chosen| self.member_healthy(&chosen, effective, visited))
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
    ) -> Option<u64> {
        if !self.member_available(member) {
            return None;
        }
        match member {
            GroupMember::Direct => Some(0),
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
                    let chosen = self.choose_member_inner(group, effective, visited, false)?;
                    self.member_latency(&chosen, effective, visited)
                });
                visited.remove(name);
                result
            }
        }
    }
}
