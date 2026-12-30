//! Credential-free Mihomo-faithful view-model builder for desktop and mobile UIs.

use crate::config::{ClientConfig, ClientIngressMode, ProjectedQuotaReset, ProjectionQuotaLimit};
use crate::metrics::MetricsSnapshot;
use crate::policy_groups::{
    CompiledGroup, CompiledGroups, GroupMember, GroupType, HealthRegistry, PolicyContext,
    PolicyEndpoint,
};
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode, RuleDiagnostic, RuleProviderBehavior};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

/// Top-level snapshot pushed into the shared Slint UI crate.
#[derive(Debug, Clone)]
pub struct SessionView {
    pub version: &'static str,
    pub profile: ResourceProfile,
    pub connected: bool,
    pub connecting: bool,
    pub connected_seconds: u64,
    pub routing_mode: RoutingMode,
    pub ingress_mode: ClientIngressMode,
    pub mixed_listen: SocketAddr,
    pub disallowed_apps: Vec<String>,
    pub theme_mode: String,
    pub launch_at_login: bool,
    pub close_to_tray: bool,
    pub hide_dock_icon: bool,
    pub low_memory_hard: bool,
    pub bootstrap_dns: String,
    pub tunnel_dns: String,
    pub has_endpoints: bool,
    pub is_mihomo_feed: bool,
    pub endpoint_count: usize,
    pub primary_group_title: String,
    pub primary_group_meta: String,
    pub primary_latency_text: String,
    pub primary_latency_med: bool,
    pub primary_has_latency: bool,
    pub rules_summary: String,
    pub rules_head_meta: String,
    pub local_rules_text: String,
    pub local_match_line: Option<usize>,
    pub has_match_rule: bool,
    pub groups: Vec<PolicyGroupView>,
    pub rules: Vec<RuleRowView>,
    pub diagnostics: Vec<RuleDiagnostic>,
    pub providers: Vec<RuleProviderView>,
    pub geoip_codes: Vec<String>,
    pub target_chips: Vec<String>,
    pub syntax_chips: Vec<SyntaxChipView>,
    pub subscription_title: String,
    pub subscription_meta: String,
    pub subscription_url_masked: String,
    pub has_quota: bool,
    pub quota_limits: Vec<QuotaLimitView>,
    pub last_sync_error: Option<String>,
    pub metrics: MetricsSnapshot,
}

#[derive(Debug, Clone)]
pub struct PolicyGroupView {
    pub name: String,
    pub kind_label: String,
    pub is_select: bool,
    pub is_global_active: bool,
    pub resolution_text: String,
    pub latency_text: String,
    pub latency_med: bool,
    pub has_latency: bool,
    pub auto_note: String,
    pub members: Vec<GroupMemberView>,
}

#[derive(Debug, Clone)]
pub struct GroupMemberView {
    pub name: String,
    pub raw_id: String,
    pub meta: String,
    pub latency_text: String,
    pub latency_med: bool,
    pub has_latency: bool,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct RuleRowView {
    pub ordinal: usize,
    pub source_label: String,
    pub is_local: bool,
    pub rule_type: String,
    pub payload: String,
    pub sub_note: String,
    pub flags: String,
    pub target: String,
    pub target_kind: String,
    pub shadowed: bool,
}

#[derive(Debug, Clone)]
pub struct RuleProviderView {
    pub name: String,
    pub behavior: String,
    pub entries: usize,
    pub ref_count: usize,
}

#[derive(Debug, Clone)]
pub struct SyntaxChipView {
    pub label: String,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct QuotaLimitView {
    pub node_id: String,
    pub limit_text: String,
    pub reset_text: String,
}

#[derive(Debug, Clone)]
pub struct ViewInputs<'a> {
    pub config: &'a ClientConfig,
    pub profile: ResourceProfile,
    pub connected: bool,
    pub connecting: bool,
    pub connected_seconds: u64,
    pub live_routing: Option<&'a crate::routing::CompiledRouting>,
    pub health: Option<&'a HealthRegistry>,
    pub last_sync_error: Option<&'a str>,
    pub metrics: MetricsSnapshot,
}

pub fn build_session_view(inputs: ViewInputs<'_>) -> SessionView {
    let config = inputs.config;
    let ingress = config.ingress.clone().unwrap_or_default();
    let endpoint_names: BTreeMap<String, String> = config
        .endpoints
        .iter()
        .map(|ep| (ep.id.clone(), ep.name.clone()))
        .collect();
    let endpoint_kinds: BTreeMap<String, String> = config
        .endpoints
        .iter()
        .map(|ep| {
            let label = match ep.server.transport {
                crate::config::TransportConfig::Reality { .. } => "VLESS · REALITY",
                crate::config::TransportConfig::Ss2022 { .. } => "SS2022",
                crate::config::TransportConfig::Hysteria2 { .. } => "Hysteria2",
            };
            (ep.id.clone(), label.to_owned())
        })
        .collect();
    let compiled = if inputs.live_routing.is_none() {
        let policy_endpoints: Vec<PolicyEndpoint> = config
            .endpoints
            .iter()
            .map(|ep| PolicyEndpoint {
                id: ep.id.clone(),
                name: ep.name.clone(),
            })
            .collect();
        let selected_id = config.effective_selected_id();
        let ctx = PolicyContext {
            endpoints: &policy_endpoints,
            selected_endpoint: (!selected_id.is_empty()).then_some(selected_id.as_str()),
            legacy_server: config.server.is_some(),
        };
        config
            .routing
            .compile_with_context(inputs.profile.max_rules(), ctx)
            .ok()
    } else {
        None
    };
    let active_routing = inputs.live_routing.or(compiled.as_ref());
    let groups_compiled = active_routing.map(|c| &c.groups);
    let is_mihomo_feed = config.projection.is_none()
        && (!config.routing.proxy_groups.is_empty()
            || !config.routing.subscription_rules.is_empty()
            || !config.routing.rule_providers.is_empty());

    let groups = build_groups_view(
        config,
        groups_compiled,
        &endpoint_names,
        &endpoint_kinds,
        inputs.health,
    );
    let (rules, local_count, sub_count, local_match_line, has_match_rule, ref_counts) =
        build_rule_rows(&config.routing, &endpoint_names);
    let diagnostics = active_routing
        .map(|c| c.diagnostics.clone())
        .unwrap_or_default();

    let providers: Vec<RuleProviderView> = config
        .routing
        .rule_providers
        .iter()
        .map(|(name, p)| RuleProviderView {
            name: name.clone(),
            behavior: match p.behavior {
                RuleProviderBehavior::Classical => "classical",
                RuleProviderBehavior::Domain => "domain",
                RuleProviderBehavior::Ipcidr => "ipcidr",
            }
            .to_owned(),
            entries: p.payload.len(),
            ref_count: ref_counts.get(name).copied().unwrap_or(0),
        })
        .collect();

    let mut target_chips: Vec<String> = config
        .routing
        .proxy_groups
        .iter()
        .filter(|g| !g.hidden)
        .map(|g| g.name.clone())
        .collect();
    if !is_mihomo_feed {
        for ep in &config.endpoints {
            target_chips.push(ep.name.clone());
        }
    }
    target_chips.push("DIRECT".to_owned());
    target_chips.push("REJECT".to_owned());

    let syntax_chips = vec![
        chip("DOMAIN-SUFFIX", "DOMAIN-SUFFIX,example.com,"),
        chip("RULE-SET", "RULE-SET,ProviderName,"),
        chip("IP-CIDR", "IP-CIDR,10.0.0.0/8,DIRECT,no-resolve"),
        chip("PROCESS-NAME", "PROCESS-NAME,app,"),
        chip("DST-PORT", "DST-PORT,443,"),
        chip("AND", "AND,((DST-PORT,22),(GEOIP,CN,no-resolve)),DIRECT"),
    ];

    let (primary_title, primary_meta, primary_lat, primary_med, primary_has_lat) =
        primary_summary(config, &groups);

    let rules_summary = if is_mihomo_feed {
        format!(
            "本地 {local_count} 条前置 · 订阅 {sub_count} 条 · 规则集 {} 个",
            providers.len()
        )
    } else if config.projection.is_some()
        && !config.endpoints.is_empty()
        && (!config.routing.proxy_groups.is_empty() || sub_count > 0)
    {
        format!(
            "本地 {local_count} 条前置 · 内置策略 {sub_count} 条 · 规则集 {} 个",
            providers.len()
        )
    } else if config.projection.is_some() {
        format!("本地 {local_count} 条 · 托管投影无订阅规则")
    } else {
        format!("本地 {local_count} 条 · 订阅 {sub_count} 条")
    };
    let rules_head_meta = format!("本地 {local_count} · 订阅 {sub_count}");

    let quota_limits: Vec<QuotaLimitView> = config
        .projection
        .as_ref()
        .and_then(|p| p.quota.as_ref())
        .map(|q| q.limits.iter().map(format_quota_limit).collect())
        .unwrap_or_default();
    let has_quota = !quota_limits.is_empty();

    let (sub_title, sub_meta, sub_masked) = subscription_summary(
        config,
        is_mihomo_feed,
        config
            .routing
            .proxy_groups
            .iter()
            .filter(|g| !g.hidden)
            .count(),
        providers.len(),
    );

    SessionView {
        version: crate::version(),
        profile: inputs.profile,
        connected: inputs.connected,
        connecting: inputs.connecting,
        connected_seconds: inputs.connected_seconds,
        routing_mode: config.routing.mode,
        ingress_mode: ingress.mode,
        mixed_listen: ingress.mixed_listen,
        disallowed_apps: ingress.disallowed_apps,
        theme_mode: ingress.theme_mode,
        launch_at_login: ingress.launch_at_login,
        close_to_tray: ingress.close_to_tray,
        hide_dock_icon: ingress.hide_dock_icon,
        low_memory_hard: ingress.low_memory_hard,
        bootstrap_dns: config
            .dns
            .bootstrap_upstream
            .clone()
            .unwrap_or_else(|| config.dns.upstream.clone()),
        tunnel_dns: config.dns.upstream.clone(),
        has_endpoints: !config.endpoints.is_empty() || config.server.is_some(),
        is_mihomo_feed,
        endpoint_count: config.endpoints.len(),
        primary_group_title: primary_title,
        primary_group_meta: primary_meta,
        primary_latency_text: primary_lat,
        primary_latency_med: primary_med,
        primary_has_latency: primary_has_lat,
        rules_summary,
        rules_head_meta,
        local_rules_text: config.routing.rules.join("\n"),
        local_match_line,
        has_match_rule,
        groups,
        rules,
        diagnostics,
        providers,
        geoip_codes: config.routing.geoip.keys().cloned().collect(),
        target_chips,
        syntax_chips,
        subscription_title: sub_title,
        subscription_meta: sub_meta,
        subscription_url_masked: sub_masked,
        has_quota,
        quota_limits,
        last_sync_error: inputs.last_sync_error.map(str::to_owned),
        metrics: inputs.metrics,
    }
}

fn chip(label: &str, snippet: &str) -> SyntaxChipView {
    SyntaxChipView {
        label: label.to_owned(),
        snippet: snippet.to_owned(),
    }
}

fn build_groups_view(
    config: &ClientConfig,
    compiled: Option<&CompiledGroups>,
    endpoint_names: &BTreeMap<String, String>,
    endpoint_kinds: &BTreeMap<String, String>,
    health: Option<&HealthRegistry>,
) -> Vec<PolicyGroupView> {
    let Some(compiled) = compiled else {
        return Vec::new();
    };
    let mut order: Vec<String> = Vec::new();
    if config.routing.mode == RoutingMode::Global {
        order.push("GLOBAL".to_owned());
    }
    for group in &config.routing.proxy_groups {
        if !group.hidden {
            order.push(group.name.clone());
        }
    }
    if config.routing.mode != RoutingMode::Global {
        order.push("GLOBAL".to_owned());
    }

    order
        .into_iter()
        .filter_map(|name| {
            let group = compiled.groups().get(&name)?;
            Some(group_view(
                config,
                compiled,
                group,
                endpoint_names,
                endpoint_kinds,
                health,
            ))
        })
        .collect()
}

fn group_view(
    config: &ClientConfig,
    compiled: &CompiledGroups,
    group: &CompiledGroup,
    endpoint_names: &BTreeMap<String, String>,
    endpoint_kinds: &BTreeMap<String, String>,
    health: Option<&HealthRegistry>,
) -> PolicyGroupView {
    let is_select = group.kind == GroupType::Select;
    let is_global_active = group.name == "GLOBAL" && config.routing.mode == RoutingMode::Global;
    let kind_label = if group.name == "GLOBAL" {
        if is_global_active {
            "Select · 全局生效"
        } else {
            "Select · 仅全局模式"
        }
    } else {
        match group.kind {
            GroupType::Select => "Select",
            GroupType::UrlTest => "URLTest",
            GroupType::Fallback => "Fallback",
            GroupType::LoadBalance => "LoadBalance",
            GroupType::Relay => "Relay",
        }
    }
    .to_owned();

    let resolved =
        compiled.resolve_target_readonly(&crate::routing::PolicyTarget::Group(group.name.clone()));
    let selected_member = if is_select {
        compiled
            .chosen_member_readonly(&group.name)
            .or_else(|| group.selected.clone())
            .or_else(|| group.default_selected.clone())
    } else {
        None
    };

    let (leaf_name, lat_opt) = match &resolved {
        crate::routing::ResolvedTarget::Direct => ("DIRECT".to_owned(), None),
        crate::routing::ResolvedTarget::Reject => ("REJECT".to_owned(), None),
        crate::routing::ResolvedTarget::Proxy => ("PROXY".to_owned(), None),
        crate::routing::ResolvedTarget::Endpoint(id) => {
            let label = endpoint_names
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.clone());
            let lat = lookup_latency(health, id, group.url.as_deref());
            (label, lat)
        }
    };
    let resolution_text = match &selected_member {
        Some(member) => {
            let direct = member_label(member, endpoint_names);
            if direct != leaf_name && leaf_name != "DIRECT" && leaf_name != "REJECT" {
                format!("{direct} -> {leaf_name}")
            } else {
                leaf_name.clone()
            }
        }
        None => leaf_name.clone(),
    };
    let (latency_text, latency_med, has_latency) = format_latency(lat_opt);
    let auto_note = match group.kind {
        GroupType::UrlTest => {
            let interval = group
                .interval
                .unwrap_or(crate::policy_groups::DEFAULT_PROBE_INTERVAL_SECS);
            let tol = group.tolerance.unwrap_or(0);
            format!("URLTest · {interval}s · 容差 {tol}ms · 自动探测选择")
        }
        GroupType::Fallback => {
            let interval = group
                .interval
                .unwrap_or(crate::policy_groups::DEFAULT_PROBE_INTERVAL_SECS);
            format!("Fallback · {interval}s · 自动回退选择")
        }
        GroupType::LoadBalance => "LoadBalance · round-robin · 自动轮询".to_owned(),
        _ => String::new(),
    };

    let members = group
        .members
        .iter()
        .map(|member| {
            let selected = match &selected_member {
                Some(sel) => sel == member,
                None => match (member, &resolved) {
                    (GroupMember::Endpoint(id), crate::routing::ResolvedTarget::Endpoint(rid)) => {
                        id == rid
                    }
                    (GroupMember::Direct, crate::routing::ResolvedTarget::Direct) => true,
                    (GroupMember::Reject, crate::routing::ResolvedTarget::Reject) => true,
                    _ => false,
                },
            };
            let raw_id = member_raw_id(member);
            let name = member_label(member, endpoint_names);
            let (meta, lat) = match member {
                GroupMember::Direct => ("直连出站".to_owned(), None),
                GroupMember::Reject => ("拒绝连接".to_owned(), None),
                GroupMember::Proxy => ("当前节点".to_owned(), None),
                GroupMember::Endpoint(id) => (
                    endpoint_kinds
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| "节点".to_owned()),
                    lookup_latency(health, id, group.url.as_deref()),
                ),
                GroupMember::Group(child) => {
                    let sub_kind = compiled
                        .groups()
                        .get(child)
                        .map(|g| match g.kind {
                            GroupType::Select => "Select",
                            GroupType::UrlTest => "URLTest",
                            GroupType::Fallback => "Fallback",
                            GroupType::LoadBalance => "LoadBalance",
                            GroupType::Relay => "Relay",
                        })
                        .unwrap_or("策略组");
                    (sub_kind.to_owned(), None)
                }
            };
            let (latency_text, latency_med, has_latency) = format_latency(lat);
            GroupMemberView {
                name,
                raw_id,
                meta,
                latency_text,
                latency_med,
                has_latency,
                selected,
            }
        })
        .collect();

    PolicyGroupView {
        name: group.name.clone(),
        kind_label,
        is_select,
        is_global_active,
        resolution_text,
        latency_text,
        latency_med,
        has_latency,
        auto_note,
        members,
    }
}

fn member_label(member: &GroupMember, endpoint_names: &BTreeMap<String, String>) -> String {
    match member {
        GroupMember::Direct => "DIRECT".to_owned(),
        GroupMember::Reject => "REJECT".to_owned(),
        GroupMember::Proxy => "PROXY".to_owned(),
        GroupMember::Group(name) => name.clone(),
        GroupMember::Endpoint(id) => endpoint_names
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.clone()),
    }
}

fn member_raw_id(member: &GroupMember) -> String {
    match member {
        GroupMember::Direct => "DIRECT".to_owned(),
        GroupMember::Reject => "REJECT".to_owned(),
        GroupMember::Proxy => "PROXY".to_owned(),
        GroupMember::Group(name) => name.clone(),
        GroupMember::Endpoint(id) => id.clone(),
    }
}

fn lookup_latency(
    health: Option<&HealthRegistry>,
    endpoint_id: &str,
    url: Option<&str>,
) -> Option<u64> {
    let registry = health?;
    match url {
        Some(probe_url) => registry
            .endpoint(endpoint_id, Some(probe_url))
            .filter(|h| h.healthy)
            .map(|h| h.latency_ms),
        None => registry.any_healthy_latency(endpoint_id),
    }
}

fn format_latency(lat: Option<u64>) -> (String, bool, bool) {
    match lat {
        Some(ms) => (format!("{ms} ms"), ms >= 65, true),
        None => (String::new(), false, false),
    }
}

fn primary_summary(
    config: &ClientConfig,
    groups: &[PolicyGroupView],
) -> (String, String, String, bool, bool) {
    if config.routing.mode == RoutingMode::Direct {
        return (
            "策略组".to_owned(),
            "当前为全部直连（点击可预配各组选择）".to_owned(),
            "直连".to_owned(),
            false,
            false,
        );
    }
    let visible_groups = groups.iter().filter(|g| g.name != "GLOBAL").count();
    let has_named_groups = visible_groups > 0;
    let primary_name = if config.routing.mode == RoutingMode::Global || !has_named_groups {
        "GLOBAL"
    } else {
        groups
            .iter()
            .find(|g| {
                g.name != "GLOBAL"
                    && g.is_select
                    && (g.name.contains("节点选择") || g.name.contains("PROXY"))
            })
            .or_else(|| groups.iter().find(|g| g.name != "GLOBAL"))
            .map(|g| g.name.as_str())
            .unwrap_or("GLOBAL")
    };
    let title = if config.routing.mode == RoutingMode::Global {
        "GLOBAL（全局出口）".to_owned()
    } else if !has_named_groups {
        "节点选择 (GLOBAL)".to_owned()
    } else {
        "策略组".to_owned()
    };
    if let Some(group) = groups.iter().find(|g| g.name == primary_name) {
        let meta = if config.routing.mode == RoutingMode::Global {
            format!("当前选中 {}", group.resolution_text)
        } else if has_named_groups {
            format!(
                "{} -> {} · 共 {} 个策略组",
                group.name, group.resolution_text, visible_groups
            )
        } else {
            format!(
                "{} · 共 {} 个节点",
                group.resolution_text,
                config.endpoints.len()
            )
        };
        let lat_text = if group.has_latency {
            group.latency_text.clone()
        } else {
            group.resolution_text.clone()
        };
        return (title, meta, lat_text, group.latency_med, group.has_latency);
    }
    (
        title,
        "未配置可用节点".to_owned(),
        String::new(),
        false,
        false,
    )
}

fn build_rule_rows(
    routing: &RoutingConfig,
    endpoint_names: &BTreeMap<String, String>,
) -> (
    Vec<RuleRowView>,
    usize,
    usize,
    Option<usize>,
    bool,
    BTreeMap<String, usize>,
) {
    let mut rows = Vec::new();
    let mut ref_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_match = false;
    let mut local_match_line = None;
    let mut local_count = 0usize;
    let mut sub_count = 0usize;
    let mut ord = 0usize;

    let known_groups: BTreeSet<&str> = routing
        .proxy_groups
        .iter()
        .map(|g| g.name.as_str())
        .collect();
    let endpoint_id_to_name: BTreeMap<&str, &str> = endpoint_names
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    for (source_label, is_local, lines) in [
        ("本地", true, &routing.rules),
        ("订阅", false, &routing.subscription_rules),
    ] {
        for (idx, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            ord += 1;
            if seen_match {
                rows.push(RuleRowView {
                    ordinal: ord,
                    source_label: source_label.to_owned(),
                    is_local,
                    rule_type: "已遮蔽".to_owned(),
                    payload: trimmed.to_owned(),
                    sub_note: String::new(),
                    flags: String::new(),
                    target: String::new(),
                    target_kind: "group".to_owned(),
                    shadowed: true,
                });
                continue;
            }
            let (kind, payload, target, flags) = split_rule_preview(trimmed);
            let display_target = endpoint_id_to_name
                .get(target.as_str())
                .copied()
                .unwrap_or(target.as_str())
                .to_owned();
            let target_kind = match target.to_ascii_uppercase().as_str() {
                "DIRECT" => "direct",
                "REJECT" | "REJECT-DROP" => "reject",
                _ => "group",
            }
            .to_owned();
            let mut sub_note = String::new();
            if kind == "RULE-SET" {
                if let Some(provider) = routing.rule_providers.get(&payload) {
                    let beh = match provider.behavior {
                        RuleProviderBehavior::Classical => "classical",
                        RuleProviderBehavior::Domain => "domain",
                        RuleProviderBehavior::Ipcidr => "ipcidr",
                    };
                    sub_note = format!("{beh} · {} 条", provider.payload.len());
                    *ref_counts.entry(payload.clone()).or_insert(0) += 1;
                }
            } else if !is_local
                && !known_groups.contains(target.as_str())
                && !matches!(
                    target.to_ascii_uppercase().as_str(),
                    "DIRECT" | "PROXY" | "REJECT" | "REJECT-DROP"
                )
                && !endpoint_id_to_name.contains_key(target.as_str())
                && !endpoint_names.values().any(|n| n == &target)
            {
                sub_note = format!("原目标 '{target}' 归一为 PROXY");
            }
            if is_local {
                local_count += 1;
            } else {
                sub_count += 1;
            }
            if kind == "MATCH" {
                seen_match = true;
                if is_local {
                    local_match_line = Some(idx + 1);
                }
            }
            rows.push(RuleRowView {
                ordinal: ord,
                source_label: source_label.to_owned(),
                is_local,
                rule_type: kind,
                payload,
                sub_note,
                flags,
                target: display_target,
                target_kind,
                shadowed: false,
            });
        }
    }

    (
        rows,
        local_count,
        sub_count,
        local_match_line,
        seen_match,
        ref_counts,
    )
}

fn split_rule_preview(line: &str) -> (String, String, String, String) {
    let trimmed = line.trim();
    if trimmed
        .get(..12)
        .is_some_and(|p| p.eq_ignore_ascii_case("DOMAIN-REGEX"))
        && trimmed.as_bytes().get(12) == Some(&b',')
        && let Some((regex, target)) = trimmed[13..].rsplit_once(',')
    {
        return (
            "DOMAIN-REGEX".to_owned(),
            regex.trim().to_owned(),
            target.trim().to_owned(),
            String::new(),
        );
    }
    let mut fields = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut escaped = false;
    let mut in_class = false;
    for (index, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if in_class {
            if ch == ']' {
                in_class = false;
            }
            continue;
        }
        if ch == '[' {
            in_class = true;
            continue;
        }
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                fields.push(trimmed[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    fields.push(trimmed[start..].trim());
    let kind = fields
        .first()
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    if kind == "MATCH" {
        return (
            kind,
            "全量兜底".to_owned(),
            fields.get(1).copied().unwrap_or("DIRECT").to_owned(),
            String::new(),
        );
    }
    let payload = fields.get(1).copied().unwrap_or_default().to_owned();
    let target = fields.get(2).copied().unwrap_or_default().to_owned();
    let flags = if fields.len() > 3 {
        fields[3..].join(" · ")
    } else {
        String::new()
    };
    (kind, payload, target, flags)
}

fn format_quota_limit(limit: &ProjectionQuotaLimit) -> QuotaLimitView {
    let gb = (limit.quota_limit_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
    let limit_text = if gb >= 1.0 {
        format!("节点预算 {gb:.0} GB（只读）")
    } else {
        let mb = (limit.quota_limit_bytes as f64) / (1024.0 * 1024.0);
        format!("节点预算 {mb:.0} MB（只读）")
    };
    let reset_text = match &limit.quota_reset {
        ProjectedQuotaReset::Unlimited { .. } => "不限周期".to_owned(),
        ProjectedQuotaReset::Monthly { day_of_month, .. } => format!("每月 {day_of_month} 日重置"),
    };
    QuotaLimitView {
        node_id: limit.node_id.clone(),
        limit_text,
        reset_text,
    }
}

fn subscription_summary(
    config: &ClientConfig,
    is_mihomo_feed: bool,
    group_count: usize,
    provider_count: usize,
) -> (String, String, String) {
    let Some(sub) = &config.subscription else {
        return (
            "尚未配置订阅".to_owned(),
            "可粘贴 Mihomo 订阅、XP 托管投影或分享链接".to_owned(),
            String::new(),
        );
    };
    let masked = mask_url_secret(&sub.url);
    if is_mihomo_feed {
        (
            "Mihomo 订阅".to_owned(),
            format!(
                "已加载 {group_count} 个策略组 · {provider_count} 个规则集 · {}",
                sub.updated_at
            ),
            masked,
        )
    } else if config.projection.is_some() {
        (
            "XP 托管投影".to_owned(),
            format!(
                "{} 个节点 · {group_count} 个策略组 · {provider_count} 个规则集 · {}（只读配额）",
                config.endpoints.len(),
                sub.updated_at
            ),
            masked,
        )
    } else {
        (
            "已导入节点".to_owned(),
            format!("{} 个节点 · {}", config.endpoints.len(), sub.updated_at),
            masked,
        )
    }
}

/// Masks subscription paths and query strings so tokens are never echoed in UI chrome.
pub fn mask_url_secret(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) => match url.host_str() {
            Some(host) => format!("{}://{host}/***", url.scheme()),
            None => "***".to_owned(),
        },
        Err(_) => "***".to_owned(),
    }
}
