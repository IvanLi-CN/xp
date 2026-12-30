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
        let ep_by_ref: BTreeMap<String, &crate::config::Endpoint> = endpoints
            .iter()
            .flat_map(|ep| [(ep.id.clone(), ep), (ep.name.clone(), ep)])
            .collect();

        let mut bad_ids = BTreeSet::new();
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
                continue;
            }
            if dialer_reaches_cycle(
                &ep.id,
                &ep_by_ref,
                &group_map,
                &mut BTreeSet::new(),
                &mut BTreeSet::new(),
                0,
            ) {
                skipped.push(format!("{}: dialer-proxy cycle via '{raw_dp}'", ep.name));
                bad_ids.insert(ep.id.clone());
            }
        }
        if bad_ids.is_empty() {
            break;
        }
        let dropped_names: BTreeSet<String> = endpoints
            .iter()
            .filter(|ep| bad_ids.contains(&ep.id))
            .flat_map(|ep| [ep.id.clone(), ep.name.clone()])
            .collect();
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

fn dialer_reaches_cycle(
    ep_id: &str,
    ep_by_ref: &BTreeMap<String, &crate::config::Endpoint>,
    groups: &BTreeMap<String, &ProxyGroup>,
    visiting: &mut BTreeSet<String>,
    done: &mut BTreeSet<String>,
    depth: usize,
) -> bool {
    if depth > 4 {
        return true;
    }
    if done.contains(ep_id) {
        return false;
    }
    let Some(ep) = ep_by_ref.get(ep_id).copied() else {
        return false;
    };
    let Some(raw_dp) = ep.server.dialer_proxy.as_deref() else {
        done.insert(ep_id.to_owned());
        return false;
    };
    if raw_dp.eq_ignore_ascii_case("DIRECT") {
        done.insert(ep_id.to_owned());
        return false;
    }
    if !visiting.insert(ep_id.to_owned()) {
        return true;
    }
    let mut hops = BTreeSet::new();
    collect_raw_hops(raw_dp, ep_by_ref, groups, &mut BTreeSet::new(), &mut hops);
    let cyclic = hops
        .into_iter()
        .any(|hop| dialer_reaches_cycle(&hop, ep_by_ref, groups, visiting, done, depth + 1));
    visiting.remove(ep_id);
    if !cyclic {
        done.insert(ep_id.to_owned());
    }
    cyclic
}

fn collect_raw_hops(
    target: &str,
    ep_by_ref: &BTreeMap<String, &crate::config::Endpoint>,
    groups: &BTreeMap<String, &ProxyGroup>,
    seen_groups: &mut BTreeSet<String>,
    out_ep_ids: &mut BTreeSet<String>,
) {
    if let Some(ep) = ep_by_ref.get(target) {
        out_ep_ids.insert(ep.id.clone());
        return;
    }
    if !seen_groups.insert(target.to_owned()) {
        return;
    }
    if let Some(group) = groups.get(target) {
        for member in &group.proxies {
            collect_raw_hops(member, ep_by_ref, groups, seen_groups, out_ep_ids);
        }
    }
}
