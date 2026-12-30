//! Policy group view-model construction including hidden groups, locks, and dry-run status.

use super::{GroupMemberView, PolicyGroupView};
use crate::config::ClientConfig;
use crate::policy_groups::{CompiledGroup, CompiledGroups, GroupMember, GroupType, HealthRegistry};
use crate::routing::{PolicyTarget, ResolvedTarget, RoutingMode};
use std::collections::BTreeMap;

pub(super) fn build_groups_views(
    config: &ClientConfig,
    compiled: Option<&CompiledGroups>,
    endpoint_names: &BTreeMap<String, String>,
    endpoint_kinds: &BTreeMap<String, String>,
    health: Option<&HealthRegistry>,
) -> (Vec<PolicyGroupView>, Vec<PolicyGroupView>) {
    let Some(compiled) = compiled else {
        return (Vec::new(), Vec::new());
    };
    let mut order: Vec<(String, bool)> = Vec::new();
    if config.routing.mode == RoutingMode::Global {
        order.push(("GLOBAL".to_owned(), false));
    }
    for group in &config.routing.proxy_groups {
        order.push((group.name.clone(), group.hidden));
    }
    if config.routing.mode != RoutingMode::Global {
        order.push(("GLOBAL".to_owned(), false));
    }

    let mut visible = Vec::new();
    let mut hidden_groups = Vec::new();
    for (order_index, (name, hidden)) in order.into_iter().enumerate() {
        let Some(group) = compiled.groups().get(&name) else {
            continue;
        };
        let view = group_view(
            config,
            compiled,
            group,
            hidden,
            order_index,
            endpoint_names,
            endpoint_kinds,
            health,
        );
        if hidden {
            hidden_groups.push(view);
        } else {
            visible.push(view);
        }
    }
    (visible, hidden_groups)
}

#[allow(clippy::too_many_arguments)]
fn group_view(
    config: &ClientConfig,
    compiled: &CompiledGroups,
    group: &CompiledGroup,
    hidden: bool,
    order_index: usize,
    endpoint_names: &BTreeMap<String, String>,
    endpoint_kinds: &BTreeMap<String, String>,
    health: Option<&HealthRegistry>,
) -> PolicyGroupView {
    let is_select = group.kind == GroupType::Select;
    let is_dynamic = matches!(
        group.kind,
        GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance
    );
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

    let target = PolicyTarget::Group(group.name.clone());
    let resolved = compiled.resolve_target_readonly(&target);
    let chosen_member = compiled.chosen_member_readonly(&group.name).or_else(|| {
        if is_select {
            group
                .selected
                .clone()
                .or_else(|| group.default_selected.clone())
        } else {
            None
        }
    });

    let (leaf_name, lat_opt) =
        resolved_label_and_latency(&resolved, endpoint_names, health, group.url.as_deref());
    let resolution_text = format_resolution(chosen_member.as_ref(), &leaf_name, endpoint_names);
    let (latency_text, latency_med, has_latency) = format_latency(lat_opt);

    let locked = group.locked.is_some();
    let locked_member_label = group
        .locked
        .as_ref()
        .map(|member| member_label(member, endpoint_names))
        .unwrap_or_default();
    let (dry_run_member, dry_run_text) = if locked {
        let dry_member = compiled.chosen_member_dry_run_readonly(&group.name);
        let dry_resolved = compiled.resolve_target_dry_run_readonly(&target);
        let (dry_leaf, _) = resolved_label_and_latency(&dry_resolved, endpoint_names, None, None);
        let dry_resolution = format_resolution(dry_member.as_ref(), &dry_leaf, endpoint_names);
        let locked_unavailable = resolved == ResolvedTarget::Reject
            && !matches!(group.locked, Some(GroupMember::Reject));
        let text = if locked_unavailable {
            format!("已锁定成员不可用（已阻断），演练会切到：{dry_resolution}")
        } else if dry_resolved != resolved || dry_member != group.locked {
            format!("演练会切到：{dry_resolution}")
        } else {
            "演练与锁定一致（未触发回退）".to_owned()
        };
        (dry_member, text)
    } else {
        (None, String::new())
    };

    let auto_note = match group.kind {
        GroupType::UrlTest => {
            let interval = group
                .interval
                .unwrap_or(crate::policy_groups::DEFAULT_PROBE_INTERVAL_SECS);
            let tol = group.tolerance.unwrap_or(0);
            if locked {
                format!("URLTest · {interval}s · 容差 {tol}ms · 已锁定，仅演练不切流")
            } else {
                format!("URLTest · {interval}s · 容差 {tol}ms · 自动探测选择")
            }
        }
        GroupType::Fallback => {
            let interval = group
                .interval
                .unwrap_or(crate::policy_groups::DEFAULT_PROBE_INTERVAL_SECS);
            if locked {
                format!("Fallback · {interval}s · 已锁定，仅演练不切流")
            } else {
                format!("Fallback · {interval}s · 自动回退选择")
            }
        }
        GroupType::LoadBalance => {
            if locked {
                "LoadBalance · 已锁定，仅演练不切流".to_owned()
            } else {
                "LoadBalance · round-robin · 自动轮询".to_owned()
            }
        }
        _ => String::new(),
    };

    let members = group
        .members
        .iter()
        .map(|member| {
            let selected = match &chosen_member {
                Some(sel) => sel == member,
                None => match (member, &resolved) {
                    (GroupMember::Endpoint(id), ResolvedTarget::Endpoint(rid)) => id == rid,
                    (GroupMember::Direct, ResolvedTarget::Direct) => true,
                    (GroupMember::Reject, ResolvedTarget::Reject) => true,
                    _ => false,
                },
            };
            let member_locked = group.locked.as_ref() == Some(member);
            let dry_run_selected = locked && dry_run_member.as_ref() == Some(member);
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
                locked: member_locked,
                dry_run_selected,
            }
        })
        .collect();

    PolicyGroupView {
        name: group.name.clone(),
        kind_label,
        is_select,
        is_dynamic,
        is_global_active,
        hidden,
        order_index,
        locked,
        locked_member_label,
        dry_run_text,
        resolution_text,
        latency_text,
        latency_med,
        has_latency,
        auto_note,
        members,
    }
}

fn resolved_label_and_latency(
    resolved: &ResolvedTarget,
    endpoint_names: &BTreeMap<String, String>,
    health: Option<&HealthRegistry>,
    url: Option<&str>,
) -> (String, Option<u64>) {
    match resolved {
        ResolvedTarget::Direct => ("DIRECT".to_owned(), None),
        ResolvedTarget::Reject => ("REJECT".to_owned(), None),
        ResolvedTarget::Proxy => ("PROXY".to_owned(), None),
        ResolvedTarget::Endpoint(id) => {
            let label = endpoint_names
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.clone());
            let lat = lookup_latency(health, id, url);
            (label, lat)
        }
    }
}

fn format_resolution(
    chosen_member: Option<&GroupMember>,
    leaf_name: &str,
    endpoint_names: &BTreeMap<String, String>,
) -> String {
    match chosen_member {
        Some(member) => {
            let direct = member_label(member, endpoint_names);
            if direct != leaf_name && leaf_name != "DIRECT" && leaf_name != "REJECT" {
                format!("{direct} -> {leaf_name}")
            } else {
                leaf_name.to_owned()
            }
        }
        None => leaf_name.to_owned(),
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
