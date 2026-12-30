//! Mihomo policy-group expansion for subscription import.

use crate::policy_groups::{
    GroupType, ProxyGroup, default_group_lazy, is_builtin_member_name, is_reserved_group_name,
};
use regex::Regex;
use serde::Deserialize;
use serde_yaml_ng::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize)]
struct RawProxyGroup {
    name: String,
    #[serde(rename = "type")]
    kind: GroupType,
    #[serde(default)]
    proxies: Vec<String>,
    #[serde(rename = "use", default)]
    use_providers: Vec<String>,
    #[serde(default)]
    filter: Option<Value>,
    #[serde(rename = "exclude-filter", default)]
    exclude_filter: Option<Value>,
    #[serde(rename = "empty-fallback", default)]
    empty_fallback: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    interval: Option<u64>,
    #[serde(default)]
    tolerance: Option<u32>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default, alias = "default-selected")]
    default_selected: Option<String>,
    #[serde(default)]
    strategy: Option<String>,
    #[serde(default = "default_group_lazy")]
    lazy: bool,
    #[serde(rename = "max-failed-times", alias = "max_failed_times", default)]
    max_failed_times: Option<u32>,
    #[serde(default)]
    hidden: bool,
    #[serde(rename = "disable-udp", alias = "disable_udp", default)]
    disable_udp: bool,
}

fn compile_filter_patterns(
    value: Option<&Value>,
    field: &str,
    group: &str,
    skipped: &mut Vec<String>,
) -> Option<Vec<Regex>> {
    let Some(value) = value else {
        return Some(Vec::new());
    };
    let patterns: Vec<&str> = match value {
        Value::String(pattern) => vec![pattern.as_str()],
        Value::Sequence(items) => {
            let mut patterns = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(pattern) => patterns.push(pattern),
                    None => {
                        skipped.push(format!(
                            "proxy group '{group}': {field}[{}] is not a string",
                            index + 1
                        ));
                        return None;
                    }
                }
            }
            patterns
        }
        _ => {
            skipped.push(format!(
                "proxy group '{group}': {field} is not a string or list"
            ));
            return None;
        }
    };
    let mut compiled = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        match Regex::new(pattern) {
            Ok(regex) => compiled.push(regex),
            Err(error) => {
                skipped.push(format!("proxy group '{group}': invalid {field}: {error}"));
                return None;
            }
        }
    }
    Some(compiled)
}

pub(super) fn profile_groups(
    document: &Value,
    providers: &BTreeMap<String, Vec<Value>>,
    endpoint_names: &BTreeSet<String>,
    skipped: &mut Vec<String>,
) -> Option<Vec<ProxyGroup>> {
    let Some(value) = document.get("proxy-groups") else {
        // A Mihomo body is authoritative: omitting proxy-groups means no policy groups,
        // not that the previous feed's groups should remain installed.
        return Some(Vec::new());
    };
    let Some(sequence) = value.as_sequence() else {
        skipped.push("proxy-groups: not a list".into());
        return Some(Vec::new());
    };
    let provider_names: BTreeMap<&str, Vec<&str>> = providers
        .iter()
        .map(|(name, proxies)| {
            let names = proxies
                .iter()
                .filter_map(|proxy| proxy.get("name").and_then(Value::as_str))
                .collect();
            (name.as_str(), names)
        })
        .collect();
    let mut groups = Vec::new();
    let mut seen_names = BTreeSet::new();
    for (index, item) in sequence.iter().enumerate() {
        let group: RawProxyGroup = match serde_yaml_ng::from_value(item.clone()) {
            Ok(group) => group,
            Err(error) => {
                skipped.push(format!("proxy-groups[{}]: {error}", index + 1));
                continue;
            }
        };
        if group.kind == GroupType::Relay {
            skipped.push(format!(
                "proxy group '{}': relay is not supported by xp-client",
                group.name
            ));
            continue;
        }
        let name = group.name.trim();
        if name.is_empty() {
            skipped.push(format!("proxy group '{}': name is empty", group.name));
            continue;
        }
        if name != group.name {
            skipped.push(format!(
                "proxy group '{}': name has leading or trailing whitespace",
                group.name
            ));
            continue;
        }
        if is_reserved_group_name(name) {
            skipped.push(format!("proxy group '{name}': name is reserved"));
            continue;
        }
        if endpoint_names.contains(name) {
            skipped.push(format!(
                "proxy group '{name}': name collides with an endpoint"
            ));
            continue;
        }
        if !seen_names.insert(name.to_owned()) {
            skipped.push(format!("proxy group '{name}': duplicate name"));
            continue;
        }
        let mut members = group.proxies;
        let filter = compile_filter_patterns(group.filter.as_ref(), "filter", &group.name, skipped);
        let exclude = compile_filter_patterns(
            group.exclude_filter.as_ref(),
            "exclude-filter",
            &group.name,
            skipped,
        );
        if let (Some(filter), Some(exclude)) = (filter, exclude) {
            for provider in &group.use_providers {
                let Some(names) = provider_names.get(provider.as_str()) else {
                    skipped.push(format!(
                        "proxy group '{}': unknown proxy-provider '{provider}'",
                        group.name
                    ));
                    continue;
                };
                for name in names {
                    if !filter.is_empty() && !filter.iter().any(|regex| regex.is_match(name)) {
                        continue;
                    }
                    if exclude.iter().any(|regex| regex.is_match(name)) {
                        continue;
                    }
                    if !members.iter().any(|member| member == name) {
                        members.push((*name).to_owned());
                    }
                }
            }
        }
        if members.is_empty()
            && let Some(fallback) = group.empty_fallback
        {
            members.push(fallback);
        }
        groups.push(ProxyGroup {
            name: group.name,
            kind: group.kind,
            proxies: members,
            url: group.url,
            interval: group.interval,
            tolerance: group.tolerance,
            timeout: group.timeout,
            default_selected: group.default_selected,
            strategy: group.strategy,
            lazy: group.lazy,
            max_failed_times: group.max_failed_times.filter(|&n| n > 0),
            hidden: group.hidden,
            disable_udp: group.disable_udp,
        });
    }
    let group_names: BTreeSet<String> = groups.iter().map(|group| group.name.clone()).collect();
    for group in &mut groups {
        let name = group.name.clone();
        let mut kept = Vec::with_capacity(group.proxies.len());
        for member in std::mem::take(&mut group.proxies) {
            if endpoint_names.contains(&member)
                || group_names.contains(&member)
                || is_builtin_member_name(&member)
            {
                kept.push(member);
            } else {
                skipped.push(format!(
                    "proxy group '{name}': member '{member}' was skipped"
                ));
            }
        }
        group.proxies = kept;
        if let Some(default) = group.default_selected.as_deref()
            && !group.proxies.iter().any(|member| member == default)
        {
            skipped.push(format!(
                "proxy group '{name}': default-selected '{default}' was skipped"
            ));
            group.default_selected = None;
        }
    }
    loop {
        let empty: BTreeSet<String> = groups
            .iter()
            .filter(|group| group.proxies.is_empty())
            .map(|group| group.name.clone())
            .collect();
        if empty.is_empty() {
            break;
        }
        for name in &empty {
            skipped.push(format!("proxy group '{name}': no supported members remain"));
        }
        groups.retain(|group| !empty.contains(&group.name));
        for group in &mut groups {
            group.proxies.retain(|member| !empty.contains(member));
            if group
                .default_selected
                .as_deref()
                .is_some_and(|member| empty.contains(member))
            {
                group.default_selected = None;
            }
        }
    }
    Some(groups)
}

/// Drops chained endpoints whose `dialer-proxy` target is missing or cyclic, then prunes groups.
pub(super) fn prune_invalid_dialer_proxy_endpoints(
    endpoints: &mut Vec<crate::config::Endpoint>,
    groups: &mut Vec<ProxyGroup>,
    skipped: &mut Vec<String>,
) {
    loop {
        let endpoint_refs: BTreeSet<String> = endpoints
            .iter()
            .flat_map(|ep| [ep.id.clone(), ep.name.clone()])
            .collect();
        let group_map: BTreeMap<String, &ProxyGroup> =
            groups.iter().map(|g| (g.name.clone(), g)).collect();
        let ep_by_ref = build_endpoint_ref_map(endpoints);

        let mut bad_ids = BTreeSet::new();
        // Phase 1: drop endpoints whose dialer-proxy target does not exist.
        for ep in endpoints.iter() {
            let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
                continue;
            };
            let valid_target = raw_dp.eq_ignore_ascii_case("DIRECT")
                || group_map.contains_key(raw_dp)
                || endpoint_refs.contains(raw_dp);
            if !valid_target {
                skipped.push(format!(
                    "{}: dialer-proxy '{raw_dp}' is unavailable",
                    ep.name
                ));
                bad_ids.insert(ep.id.clone());
            }
        }
        // Phase 2a/2b/2c: drop direct cycle/depth offenders before strict worst-case checks
        // so valid chained endpoints sharing a group with a bad member survive once pruned.
        if bad_ids.is_empty() {
            let mut hops_by_ep: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            let mut direct_by_ep: BTreeSet<String> = BTreeSet::new();
            for ep in endpoints.iter() {
                let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
                    continue;
                };
                if raw_dp.eq_ignore_ascii_case("DIRECT") {
                    direct_by_ep.insert(ep.id.clone());
                    hops_by_ep.insert(ep.id.clone(), BTreeSet::new());
                    continue;
                }
                let mut hops = BTreeSet::new();
                let mut reaches_direct = false;
                collect_raw_hops(
                    raw_dp,
                    &ep_by_ref,
                    &group_map,
                    &mut BTreeSet::new(),
                    &mut hops,
                    &mut reaches_direct,
                );
                if reaches_direct {
                    direct_by_ep.insert(ep.id.clone());
                }
                hops_by_ep.insert(ep.id.clone(), hops);
            }
            let min_heights = min_valid_dialer_heights(endpoints, &hops_by_ep, &direct_by_ep);
            for ep in endpoints.iter() {
                if let Some(raw_dp) = ep.server.dialer_proxy.as_deref()
                    && !min_heights.contains_key(&ep.id)
                {
                    skipped.push(format!(
                        "{}: dialer-proxy cycle or depth limit via '{raw_dp}'",
                        ep.name
                    ));
                    bad_ids.insert(ep.id.clone());
                }
            }
            if bad_ids.is_empty() {
                for ep in endpoints.iter() {
                    if let Some(raw_dp) = ep.server.dialer_proxy.as_deref()
                        && endpoint_in_cycle(&ep.id, &hops_by_ep)
                    {
                        skipped.push(format!(
                            "{}: dialer-proxy cycle or depth limit via '{raw_dp}'",
                            ep.name
                        ));
                        bad_ids.insert(ep.id.clone());
                    }
                }
            }
            if bad_ids.is_empty() {
                let failing: BTreeSet<String> = endpoints
                    .iter()
                    .filter(|ep| ep.server.dialer_proxy.is_some())
                    .filter(|ep| {
                        dialer_chain_height(
                            &ep.id,
                            &ep_by_ref,
                            &group_map,
                            &mut BTreeSet::new(),
                            &mut BTreeMap::new(),
                            0,
                        )
                        .is_none()
                    })
                    .map(|ep| ep.id.clone())
                    .collect();
                if !failing.is_empty() {
                    let frontier: BTreeSet<String> = failing
                        .iter()
                        .filter(|id| {
                            hops_by_ep
                                .get(*id)
                                .is_none_or(|hops| hops.iter().all(|h| !failing.contains(h)))
                        })
                        .cloned()
                        .collect();
                    let prune_set = if frontier.is_empty() {
                        &failing
                    } else {
                        &frontier
                    };
                    for ep in endpoints.iter() {
                        if let Some(raw_dp) = ep.server.dialer_proxy.as_deref()
                            && prune_set.contains(&ep.id)
                        {
                            skipped.push(format!(
                                "{}: dialer-proxy cycle or depth limit via '{raw_dp}'",
                                ep.name
                            ));
                            bad_ids.insert(ep.id.clone());
                        }
                    }
                }
            }
        }
        if bad_ids.is_empty() {
            break;
        }
        let dropped_names = collect_dropped_endpoint_refs(endpoints, &bad_ids);
        endpoints.retain(|ep| !bad_ids.contains(&ep.id));
        for group in groups.iter_mut() {
            group
                .proxies
                .retain(|member| !dropped_names.contains(member));
            if group
                .default_selected
                .as_deref()
                .is_some_and(|member| dropped_names.contains(member))
            {
                group.default_selected = None;
            }
        }
        loop {
            let empty: BTreeSet<String> = groups
                .iter()
                .filter(|g| g.proxies.is_empty())
                .map(|g| g.name.clone())
                .collect();
            if empty.is_empty() {
                break;
            }
            for name in &empty {
                skipped.push(format!("proxy group '{name}': no supported members remain"));
            }
            groups.retain(|g| !empty.contains(&g.name));
            for group in groups.iter_mut() {
                group.proxies.retain(|member| !empty.contains(member));
                if group
                    .default_selected
                    .as_deref()
                    .is_some_and(|member| empty.contains(member))
                {
                    group.default_selected = None;
                }
            }
        }
    }
}

/// Drops one wave of config endpoints whose `dialer_proxy` target no longer exists.
///
/// Display names shared by surviving endpoints are excluded from the returned reference set
/// so callers never strip valid group members, selections, locks, or local rules.
pub(crate) fn prune_config_dangling_dialer_endpoints(
    config: &mut crate::config::ClientConfig,
) -> BTreeSet<String> {
    let group_names: BTreeSet<&str> = config
        .routing
        .proxy_groups
        .iter()
        .map(|g| g.name.as_str())
        .collect();
    let endpoint_refs: BTreeSet<&str> = config
        .endpoints
        .iter()
        .flat_map(|ep| [ep.id.as_str(), ep.name.as_str()])
        .collect();
    let bad_ids: BTreeSet<String> = config
        .endpoints
        .iter()
        .filter_map(|ep| {
            let dp = ep.server.dialer_proxy.as_deref()?.trim();
            let valid = dp.eq_ignore_ascii_case("DIRECT")
                || group_names.contains(dp)
                || endpoint_refs.contains(dp);
            (!valid).then(|| ep.id.clone())
        })
        .collect();
    if bad_ids.is_empty() {
        return BTreeSet::new();
    }
    let dropped_refs = collect_dropped_endpoint_refs(&config.endpoints, &bad_ids);
    config.endpoints.retain(|ep| !bad_ids.contains(&ep.id));
    if bad_ids.contains(&config.selected) || dropped_refs.contains(&config.selected) {
        config.selected.clear();
    }
    config
        .routing
        .group_selections
        .retain(|_, value| !dropped_refs.contains(value));
    config
        .routing
        .group_locks
        .retain(|_, value| !dropped_refs.contains(value));
    for group in &mut config.routing.proxy_groups {
        group.proxies.retain(|m| !dropped_refs.contains(m));
        if group
            .default_selected
            .as_deref()
            .is_some_and(|m| dropped_refs.contains(m))
        {
            group.default_selected = None;
        }
    }
    dropped_refs
}

/// First-wins display-name index matching `policy_groups::endpoint_index`.
fn build_endpoint_ref_map(
    endpoints: &[crate::config::Endpoint],
) -> BTreeMap<String, &crate::config::Endpoint> {
    let mut ep_by_ref: BTreeMap<String, &crate::config::Endpoint> = BTreeMap::new();
    for ep in endpoints {
        if ep.name != ep.id {
            ep_by_ref.entry(ep.name.clone()).or_insert(ep);
        }
        ep_by_ref.insert(ep.id.clone(), ep);
    }
    ep_by_ref
}

fn collect_dropped_endpoint_refs(
    endpoints: &[crate::config::Endpoint],
    bad_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let surviving_names: BTreeSet<&str> = endpoints
        .iter()
        .filter(|ep| !bad_ids.contains(&ep.id))
        .map(|ep| ep.name.as_str())
        .collect();
    let mut dropped = BTreeSet::new();
    for ep in endpoints {
        if bad_ids.contains(&ep.id) {
            dropped.insert(ep.id.clone());
            if !surviving_names.contains(ep.name.as_str()) {
                dropped.insert(ep.name.clone());
            }
        }
    }
    dropped
}

fn dialer_chain_height(
    ep_id: &str,
    ep_by_ref: &BTreeMap<String, &crate::config::Endpoint>,
    groups: &BTreeMap<String, &ProxyGroup>,
    visiting: &mut BTreeSet<String>,
    heights: &mut BTreeMap<String, usize>,
    depth: usize,
) -> Option<usize> {
    let max_depth = crate::config::MAX_DIALER_CHAIN_DEPTH;
    if depth > max_depth {
        return None;
    }
    if let Some(&height) = heights.get(ep_id) {
        return (depth.saturating_add(height) <= max_depth).then_some(height);
    }
    let Some(ep) = ep_by_ref.get(ep_id).copied() else {
        return Some(0);
    };
    let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
        heights.insert(ep_id.to_owned(), 0);
        return Some(0);
    };
    if raw_dp.eq_ignore_ascii_case("DIRECT") {
        heights.insert(ep_id.to_owned(), 1);
        return (depth.saturating_add(1) <= max_depth).then_some(1);
    }
    if !visiting.insert(ep_id.to_owned()) {
        return None;
    }
    let mut hops = BTreeSet::new();
    let mut reaches_direct = false;
    collect_raw_hops(
        raw_dp,
        ep_by_ref,
        groups,
        &mut BTreeSet::new(),
        &mut hops,
        &mut reaches_direct,
    );
    let mut max_child = 0usize;
    for hop in hops {
        let Some(child) =
            dialer_chain_height(&hop, ep_by_ref, groups, visiting, heights, depth + 1)
        else {
            visiting.remove(ep_id);
            return None;
        };
        max_child = max_child.max(child);
    }
    visiting.remove(ep_id);
    let height = max_child.saturating_add(1);
    if depth.saturating_add(height) > max_depth {
        return None;
    }
    heights.insert(ep_id.to_owned(), height);
    Some(height)
}

fn min_valid_dialer_heights(
    endpoints: &[crate::config::Endpoint],
    hops_by_ep: &BTreeMap<String, BTreeSet<String>>,
    direct_by_ep: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut heights = BTreeMap::new();
    for ep in endpoints {
        if ep.server.dialer_proxy.is_none() {
            heights.insert(ep.id.clone(), 0);
        }
    }
    for h in 1..=crate::config::MAX_DIALER_CHAIN_DEPTH {
        let mut next = Vec::new();
        for ep in endpoints {
            if heights.contains_key(&ep.id) {
                continue;
            }
            let via_direct = h == 1 && direct_by_ep.contains(&ep.id);
            let via_hop = hops_by_ep
                .get(&ep.id)
                .is_some_and(|hops| hops.iter().any(|hop| heights.get(hop) == Some(&(h - 1))));
            if via_direct || via_hop {
                next.push(ep.id.clone());
            }
        }
        for id in next {
            heights.insert(id, h);
        }
    }
    heights
}

fn endpoint_in_cycle(start: &str, hops_by_ep: &BTreeMap<String, BTreeSet<String>>) -> bool {
    let mut seen = BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    if let Some(hops) = hops_by_ep.get(start) {
        for hop in hops {
            if hop == start {
                return true;
            }
            if seen.insert(hop.as_str()) {
                queue.push_back(hop.as_str());
            }
        }
    }
    while let Some(node) = queue.pop_front() {
        if let Some(hops) = hops_by_ep.get(node) {
            for hop in hops {
                if hop == start {
                    return true;
                }
                if seen.insert(hop.as_str()) {
                    queue.push_back(hop.as_str());
                }
            }
        }
    }
    false
}

fn collect_raw_hops(
    target: &str,
    ep_by_ref: &BTreeMap<String, &crate::config::Endpoint>,
    groups: &BTreeMap<String, &ProxyGroup>,
    seen_groups: &mut BTreeSet<String>,
    out_ep_ids: &mut BTreeSet<String>,
    reaches_direct: &mut bool,
) {
    if target.eq_ignore_ascii_case("DIRECT") {
        *reaches_direct = true;
        return;
    }
    if let Some(ep) = ep_by_ref.get(target) {
        out_ep_ids.insert(ep.id.clone());
        return;
    }
    if !seen_groups.insert(target.to_owned()) {
        return;
    }
    if let Some(group) = groups.get(target) {
        for member in &group.proxies {
            collect_raw_hops(
                member,
                ep_by_ref,
                groups,
                seen_groups,
                out_ep_ids,
                reaches_direct,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Endpoint, ServerConfig, TransportConfig};
    use crate::policy_groups::GroupType;

    fn ss_ep(name: &str, dialer_proxy: Option<&str>) -> Endpoint {
        Endpoint {
            id: name.to_owned(),
            name: name.to_owned(),
            node_id: None,
            node_name: None,
            region: None,
            server: ServerConfig {
                address: "198.51.100.10:8388".to_owned(),
                transport: TransportConfig::Ss2022 {
                    server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                    user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
                },
                dialer_proxy: dialer_proxy.map(str::to_owned),
            },
        }
    }

    fn sel(name: &str, members: &[&str]) -> ProxyGroup {
        ProxyGroup {
            name: name.to_owned(),
            kind: GroupType::Select,
            proxies: members.iter().map(|s| (*s).to_owned()).collect(),
            url: None,
            interval: None,
            tolerance: None,
            timeout: None,
            default_selected: None,
            strategy: None,
            lazy: true,
            max_failed_times: None,
            hidden: false,
            disable_udp: false,
        }
    }

    #[test]
    fn phase_2c_prunes_only_violating_frontier_and_preserves_dependent_valid_chain() {
        let mut endpoints = vec![
            ss_ep("F", None),
            ss_ep("E", Some("F")),
            ss_ep("D", Some("E")),
            ss_ep("C", Some("D")),
            ss_ep("B", Some("C")),
            ss_ep("X", Some("G")),
            ss_ep("Y", Some("H")),
        ];
        let mut groups = vec![sel("G", &["B", "F"]), sel("H", &["X", "F"])];
        let mut skipped = Vec::new();
        prune_invalid_dialer_proxy_endpoints(&mut endpoints, &mut groups, &mut skipped);
        let names: Vec<&str> = endpoints.iter().map(|e| e.name.as_str()).collect();
        assert!(
            !names.contains(&"X"),
            "frontier X must be pruned: {names:?}"
        );
        assert!(names.contains(&"Y"), "dependent Y must survive: {names:?}");
        assert!(names.contains(&"B") && names.contains(&"F"), "{names:?}");
        let h = groups.iter().find(|g| g.name == "H").expect("H survives");
        assert_eq!(h.proxies, vec!["F"]);
    }
}
