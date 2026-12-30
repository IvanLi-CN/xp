//! Multi-path `dialer-proxy` chain synthesis and IP-host fallback grouping for blueprints.

use super::{
    NODE_GROUP_INTERVAL_SECS, NODE_GROUP_MAX_FAILED_TIMES, OUTER_GROUP_INTERVAL_SECS,
    OUTER_GROUP_MAX_FAILED_TIMES, extended_business_members, fallback_group, fallback_node_label,
    normalized_server_host, protocol_priority, select_group, short_hash, unique_node_group_name,
    url_test_group,
};
use crate::config::{Endpoint, ServerConfig, TransportConfig};
use crate::policy_groups::{ProxyGroup, is_reserved_group_name};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

/// Resolves the fallback host key for endpoints without `node_id`.
///
/// When a Hysteria2 endpoint dials a bare IP literal (e.g. an IPv6 advertise_host) while
/// carrying a hostname `server_name` (SNI), group under `server_name` so it merges cleanly
/// with same-node REALITY/SS2022 endpoints even before the server emits `node_id`.
fn fallback_host_for_endpoint(endpoint: &Endpoint) -> String {
    let host = normalized_server_host(&endpoint.server.address);
    if host.parse::<IpAddr>().is_ok()
        && let TransportConfig::Hysteria2 { server_name, .. } = &endpoint.server.transport
    {
        let sni = server_name.trim().to_ascii_lowercase();
        if !sni.is_empty() && sni.parse::<IpAddr>().is_err() {
            return sni;
        }
    }
    host
}

fn protocol_short_name(transport: &TransportConfig) -> &'static str {
    match transport {
        TransportConfig::Reality { .. } => "reality",
        TransportConfig::Hysteria2 { .. } => "hy2",
        TransportConfig::Ss2022 { .. } => "ss",
    }
}

const FIXED_BLUEPRINT_GROUP_NAMES: &[&str] = &[
    "🔒 高质量",
    "💎 高质量",
    "🔒 落地",
    "🤯 落地",
    "🤯 All",
    "🚀 节点选择",
    "💎 节点选择",
    "🐟 漏网之鱼",
    "🗽 大流量",
    "📥 BT",
    "🤖 AI",
    "🎥 NETFLIX",
    "🌍 国外媒体",
    "Ⓜ️ 微软服务",
    "Xbox",
    "🎮 Steam",
    "🎮 Steam CN",
    "🎶 Spotify",
    "📲 电报信息",
    "👨‍💻 Dev",
    "🍎 苹果服务",
    "📢 谷歌FCM",
    "🌏 国内媒体",
    "💥 STUN",
    "⛔️ 广告拦截",
    "🚫 运营劫持",
    "🎯 全球直连",
    "🛑 全球拦截",
    "🍃 应用净化",
];

fn is_fixed_blueprint_group_name(name: &str) -> bool {
    FIXED_BLUEPRINT_GROUP_NAMES
        .iter()
        .any(|group| group.eq_ignore_ascii_case(name))
}

fn is_verbose_server_default_name(ep: &Endpoint) -> bool {
    if ep.id.is_empty() {
        return false;
    }
    let kind_prefix = match &ep.server.transport {
        TransportConfig::Reality { .. } => "vless-vision",
        TransportConfig::Ss2022 { .. } => "ss2022",
        TransportConfig::Hysteria2 { .. } => "hysteria2",
    };
    let suffix = format!("-{kind_prefix}-{}", ep.id);
    let Some(prefix) = ep.name.strip_suffix(&suffix) else {
        return false;
    };
    if !prefix.contains('-') {
        return false;
    }
    if let Some(node_name) = ep
        .node_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return prefix.ends_with(&format!("-{node_name}"));
    }
    true
}

/// Shortens legacy verbose `/xp-client` default names (`<user>-<node>-<kind>-<id>`) to concise
/// `{node}-{protocol}` names and disambiguates collisions with fixed blueprint group names while
/// leaving other custom tags and `policy.names` overrides untouched.
pub(super) fn shorten_projection_default_names(
    endpoints: &mut [Endpoint],
    policy_named_ids: &BTreeSet<String>,
) {
    let mut node_name_by_id: BTreeMap<String, String> = BTreeMap::new();
    for ep in endpoints.iter() {
        if let Some(id) = ep
            .node_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            && let Some(name) = ep
                .node_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        {
            node_name_by_id
                .entry(id.to_owned())
                .or_insert_with(|| name.to_owned());
        }
    }
    let mut used_node_labels = BTreeSet::new();
    let mut node_labels: BTreeMap<String, String> = BTreeMap::new();
    for (id, base) in node_name_by_id {
        let mut candidate = base.clone();
        let mut seq = 2usize;
        while !used_node_labels.insert(candidate.clone()) {
            candidate = format!("{base}-{seq}");
            seq += 1;
        }
        node_labels.insert(id, candidate);
    }

    let mut used_names: BTreeSet<String> = endpoints.iter().map(|ep| ep.id.clone()).collect();
    let mut to_rewrite = Vec::new();
    for (idx, ep) in endpoints.iter().enumerate() {
        let collides_group = is_fixed_blueprint_group_name(&ep.name);
        let verbose_default =
            !policy_named_ids.contains(&ep.id) && is_verbose_server_default_name(ep);
        if collides_group || verbose_default {
            to_rewrite.push((idx, collides_group));
        } else {
            used_names.insert(ep.name.clone());
        }
    }
    to_rewrite.sort_by(|&(a, _), &(b, _)| endpoints[a].id.cmp(&endpoints[b].id));
    for (idx, collides_group) in to_rewrite {
        let ep = &endpoints[idx];
        let base = if collides_group {
            format!("{}-node", ep.name)
        } else {
            let node_label = ep
                .node_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .and_then(|id| node_labels.get(id).cloned())
                .or_else(|| {
                    ep.node_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| fallback_node_label(&fallback_host_for_endpoint(ep)));
            format!("{node_label}-{}", protocol_short_name(&ep.server.transport))
        };
        let mut candidate = base.clone();
        let mut seq = 2usize;
        while crate::policy_groups::is_reserved_target_name(&candidate)
            || is_fixed_blueprint_group_name(&candidate)
            || !used_names.insert(candidate.clone())
        {
            candidate = format!("{base}-{seq}");
            seq += 1;
        }
        endpoints[idx].name = candidate;
    }
}

fn is_tcp_chainable(transport: &TransportConfig) -> bool {
    matches!(
        transport,
        TransportConfig::Reality { .. } | TransportConfig::Ss2022 { .. }
    )
}

fn unique_relay_group_name(
    base_label: &str,
    node_key: &str,
    used_names: &mut BTreeSet<String>,
) -> String {
    let candidate = format!("🛣️ {base_label}");
    if !is_reserved_group_name(&candidate) && used_names.insert(candidate.clone()) {
        return candidate;
    }
    let hashed = format!("🛣️ {base_label}-{}", short_hash(node_key));
    if !is_reserved_group_name(&hashed) && used_names.insert(hashed.clone()) {
        return hashed;
    }
    let mut seq = 2usize;
    loop {
        let numbered = format!("🛣️ {base_label}-{seq}");
        if !is_reserved_group_name(&numbered) && used_names.insert(numbered.clone()) {
            return numbered;
        }
        seq += 1;
    }
}

fn unique_chain_endpoint_id(
    base_id: &str,
    used_ids: &mut BTreeSet<String>,
    used_names: &mut BTreeSet<String>,
) -> String {
    let candidate = format!("{base_id}-chain");
    if !used_ids.contains(&candidate) && !used_names.contains(&candidate) {
        used_ids.insert(candidate.clone());
        used_names.insert(candidate.clone());
        return candidate;
    }
    let mut seq = 2usize;
    loop {
        let numbered = format!("{base_id}-chain-{seq}");
        if !used_ids.contains(&numbered) && !used_names.contains(&numbered) {
            used_ids.insert(numbered.clone());
            used_names.insert(numbered.clone());
            return numbered;
        }
        seq += 1;
    }
}

struct NodeBucket<'a> {
    node_key: String,
    label: String,
    group_name: String,
    direct_eps: Vec<&'a Endpoint>,
}

/// Synthesizes blueprint groups plus optional `🛣️` relay groups and `*-chain` TCP endpoints.
pub(super) fn build_blueprint_policy_inner(
    endpoints: &[Endpoint],
    preferred_selected: Option<&str>,
    include_chains: bool,
) -> (Vec<Endpoint>, Vec<ProxyGroup>) {
    let mut sanitized_direct: Vec<Endpoint> = endpoints
        .iter()
        .filter(|ep| ep.server.dialer_proxy.is_none())
        .cloned()
        .collect();
    if sanitized_direct.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut used_names: BTreeSet<String> = sanitized_direct
        .iter()
        .map(|ep| ep.id.clone())
        .chain(
            sanitized_direct
                .iter()
                .filter(|ep| !is_fixed_blueprint_group_name(&ep.name))
                .map(|ep| ep.name.clone()),
        )
        .chain(FIXED_BLUEPRINT_GROUP_NAMES.iter().map(|&n| n.to_owned()))
        .collect();
    let mut colliding_indices: Vec<usize> = sanitized_direct
        .iter()
        .enumerate()
        .filter(|(_, ep)| is_fixed_blueprint_group_name(&ep.name))
        .map(|(idx, _)| idx)
        .collect();
    colliding_indices.sort_by(|&a, &b| sanitized_direct[a].id.cmp(&sanitized_direct[b].id));
    for idx in colliding_indices {
        let base = format!("{}-node", sanitized_direct[idx].name);
        let mut candidate = base.clone();
        let mut seq = 2usize;
        while crate::policy_groups::is_reserved_target_name(&candidate)
            || is_fixed_blueprint_group_name(&candidate)
            || !used_names.insert(candidate.clone())
        {
            candidate = format!("{base}-{seq}");
            seq += 1;
        }
        sanitized_direct[idx].name = candidate;
    }
    let mut used_ids: BTreeSet<String> = sanitized_direct.iter().map(|ep| ep.id.clone()).collect();

    let mut grouped: BTreeMap<String, (String, Vec<&Endpoint>)> = BTreeMap::new();
    for endpoint in &sanitized_direct {
        let host = fallback_host_for_endpoint(endpoint);
        let node_key = endpoint
            .node_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| format!("id:{id}"))
            .unwrap_or_else(|| format!("host:{host}"));
        let label = endpoint
            .node_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_node_label(&host));
        grouped
            .entry(node_key)
            .or_insert_with(|| (label, Vec::new()))
            .1
            .push(endpoint);
    }

    let mut buckets: Vec<NodeBucket<'_>> = Vec::with_capacity(grouped.len());
    for (node_key, (label, mut eps)) in grouped {
        eps.sort_by(|a, b| {
            (
                protocol_priority(&a.server.transport),
                a.name.as_str(),
                a.id.as_str(),
            )
                .cmp(&(
                    protocol_priority(&b.server.transport),
                    b.name.as_str(),
                    b.id.as_str(),
                ))
        });
        let group_name = unique_node_group_name(&label, &node_key, &mut used_names);
        buckets.push(NodeBucket {
            node_key,
            label,
            group_name,
            direct_eps: eps,
        });
    }
    buckets.sort_by(|a, b| {
        (a.label.as_str(), a.group_name.as_str()).cmp(&(b.label.as_str(), b.group_name.as_str()))
    });

    let mut chain_endpoints: Vec<Endpoint> = Vec::new();
    let mut relay_groups: Vec<ProxyGroup> = Vec::new();
    let mut node_entries: Vec<(String, Vec<String>)> = Vec::with_capacity(buckets.len());

    let can_chain = include_chains && buckets.len() >= 2;
    for (idx, bucket) in buckets.iter().enumerate() {
        let mut member_ids: Vec<String> =
            bucket.direct_eps.iter().map(|ep| ep.id.clone()).collect();
        if can_chain {
            let chainable: Vec<&Endpoint> = bucket
                .direct_eps
                .iter()
                .copied()
                .filter(|ep| is_tcp_chainable(&ep.server.transport))
                .collect();
            if !chainable.is_empty() {
                let mut relay_hops = Vec::new();
                for (other_idx, other) in buckets.iter().enumerate() {
                    if other_idx == idx {
                        continue;
                    }
                    for ep in &other.direct_eps {
                        relay_hops.push(ep.id.clone());
                    }
                }
                if !relay_hops.is_empty() {
                    let relay_name =
                        unique_relay_group_name(&bucket.label, &bucket.node_key, &mut used_names);
                    relay_groups.push(url_test_group(&relay_name, true, relay_hops));
                    for ep in chainable {
                        let chain_id =
                            unique_chain_endpoint_id(&ep.id, &mut used_ids, &mut used_names);
                        let mut chain_name = format!("{}-chain", ep.name);
                        if chain_name != chain_id && used_names.contains(&chain_name) {
                            let hashed = format!("{}-chain-{}", ep.name, short_hash(&chain_id));
                            if !used_names.contains(&hashed) {
                                chain_name = hashed;
                            } else {
                                let mut seq = 2usize;
                                loop {
                                    let numbered = format!("{hashed}-{seq}");
                                    if !used_names.contains(&numbered) {
                                        chain_name = numbered;
                                        break;
                                    }
                                    seq += 1;
                                }
                            }
                        }
                        used_names.insert(chain_name.clone());
                        chain_endpoints.push(Endpoint {
                            id: chain_id.clone(),
                            name: chain_name,
                            node_id: ep.node_id.clone(),
                            node_name: ep.node_name.clone(),
                            region: ep.region.clone(),
                            server: ServerConfig {
                                address: ep.server.address.clone(),
                                transport: ep.server.transport.clone(),
                                dialer_proxy: Some(relay_name.clone()),
                            },
                        });
                        member_ids.push(chain_id);
                    }
                }
            }
        }
        node_entries.push((bucket.group_name.clone(), member_ids));
    }

    let mut output_endpoints = sanitized_direct;
    output_endpoints.extend(chain_endpoints);

    let node_group_names: Vec<String> = node_entries.iter().map(|(n, _)| n.clone()).collect();
    let mut all_endpoint_ids = Vec::with_capacity(output_endpoints.len());
    let mut preferred_node_group: Option<String> = None;
    for (group_name, ids) in &node_entries {
        if preferred_selected.is_some_and(|pref| ids.iter().any(|id| id == pref))
            && preferred_node_group.is_none()
        {
            preferred_node_group = Some(group_name.clone());
        }
        all_endpoint_ids.extend(ids.iter().cloned());
    }

    let mut hq_members = node_group_names.clone();
    hq_members.extend(all_endpoint_ids.iter().cloned());
    let mut select_members = node_group_names.clone();
    select_members.push("💎 高质量".to_owned());
    select_members.extend(all_endpoint_ids.iter().cloned());

    let mut groups = Vec::with_capacity(node_entries.len() + relay_groups.len() + 30);
    groups.push(select_group(
        "🔒 高质量",
        hq_members,
        preferred_node_group.clone(),
    ));
    groups.push(fallback_group(
        "💎 高质量",
        true,
        OUTER_GROUP_INTERVAL_SECS,
        OUTER_GROUP_MAX_FAILED_TIMES,
        vec![
            "🔒 高质量".to_owned(),
            "🤯 落地".to_owned(),
            "🤯 All".to_owned(),
        ],
    ));
    for (group_name, ids) in node_entries {
        groups.push(fallback_group(
            &group_name,
            false,
            NODE_GROUP_INTERVAL_SECS,
            NODE_GROUP_MAX_FAILED_TIMES,
            ids,
        ));
    }
    groups.extend(relay_groups);
    groups.push(url_test_group("🔒 落地", false, node_group_names.clone()));
    groups.push(url_test_group("🤯 落地", true, all_endpoint_ids.clone()));
    groups.push(url_test_group("🤯 All", true, node_group_names));
    groups.push(select_group(
        "🚀 节点选择",
        select_members,
        preferred_node_group,
    ));
    groups.push(fallback_group(
        "💎 节点选择",
        true,
        OUTER_GROUP_INTERVAL_SECS,
        OUTER_GROUP_MAX_FAILED_TIMES,
        vec![
            "🚀 节点选择".to_owned(),
            "🤯 落地".to_owned(),
            "🤯 All".to_owned(),
        ],
    ));

    let standard_prefix = [
        "💎 节点选择",
        "💎 高质量",
        "🗽 大流量",
        "🎯 全球直连",
        "🛑 全球拦截",
    ];
    groups.push(select_group(
        "🐟 漏网之鱼",
        extended_business_members(&standard_prefix, &all_endpoint_ids),
        None,
    ));
    groups.push(select_group(
        "🗽 大流量",
        extended_business_members(
            &["💎 节点选择", "💎 高质量", "🎯 全球直连"],
            &all_endpoint_ids,
        ),
        None,
    ));
    groups.push(select_group(
        "📥 BT",
        vec!["🎯 全球直连".to_owned(), "🗽 大流量".to_owned()],
        None,
    ));
    for name in [
        "🤖 AI",
        "🎥 NETFLIX",
        "🌍 国外媒体",
        "Ⓜ️ 微软服务",
        "Xbox",
        "🎮 Steam",
        "🎮 Steam CN",
        "🎶 Spotify",
        "📲 电报信息",
        "👨‍💻 Dev",
        "🍎 苹果服务",
        "📢 谷歌FCM",
    ] {
        groups.push(select_group(
            name,
            extended_business_members(&standard_prefix, &all_endpoint_ids),
            None,
        ));
    }
    groups.push(select_group(
        "🌏 国内媒体",
        vec!["🎯 全球直连".to_owned(), "🚀 节点选择".to_owned()],
        None,
    ));
    groups.push(select_group(
        "💥 STUN",
        vec![
            "🎯 全球直连".to_owned(),
            "💎 节点选择".to_owned(),
            "🛑 全球拦截".to_owned(),
        ],
        None,
    ));
    groups.push(select_group(
        "⛔️ 广告拦截",
        vec![
            "🛑 全球拦截".to_owned(),
            "🎯 全球直连".to_owned(),
            "💎 节点选择".to_owned(),
        ],
        None,
    ));
    groups.push(select_group(
        "🚫 运营劫持",
        vec![
            "🛑 全球拦截".to_owned(),
            "🎯 全球直连".to_owned(),
            "💎 节点选择".to_owned(),
        ],
        None,
    ));
    groups.push(select_group("🎯 全球直连", vec!["DIRECT".to_owned()], None));
    groups.push(select_group(
        "🛑 全球拦截",
        vec!["REJECT".to_owned(), "DIRECT".to_owned()],
        None,
    ));
    groups.push(select_group(
        "🍃 应用净化",
        vec!["REJECT".to_owned(), "DIRECT".to_owned()],
        None,
    ));

    (output_endpoints, groups)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy_groups::{CompiledGroups, PolicyContext, PolicyEndpoint};

    fn make_ep(id: &str, name: &str, node_id: Option<&str>, node_name: Option<&str>) -> Endpoint {
        Endpoint {
            id: id.to_owned(),
            name: name.to_owned(),
            node_id: node_id.map(str::to_owned),
            node_name: node_name.map(str::to_owned),
            region: None,
            server: ServerConfig {
                address: "edge.example:443".to_owned(),
                transport: TransportConfig::Ss2022 {
                    server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                    user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
                },
                dialer_proxy: None,
            },
        }
    }

    #[test]
    fn fixed_blueprint_group_collisions_are_disambiguated_and_compile_cleanly() {
        let mut eps = vec![
            make_ep("ep-xbox", "Xbox", Some("n1"), Some("hk2")),
            make_ep("ep-hq", "🔒 高质量", Some("n1"), Some("hk2")),
        ];
        shorten_projection_default_names(&mut eps, &BTreeSet::new());
        assert_eq!(eps[0].name, "Xbox-node");
        assert_eq!(eps[1].name, "🔒 高质量-node");
        let (policy_eps, groups) = build_blueprint_policy_inner(&eps, None, true);
        let policy_endpoints: Vec<PolicyEndpoint> = policy_eps
            .iter()
            .map(|ep| PolicyEndpoint {
                id: ep.id.clone(),
                name: ep.name.clone(),
            })
            .collect();
        CompiledGroups::compile_with_locks(
            &groups,
            &BTreeMap::new(),
            &BTreeMap::new(),
            PolicyContext {
                endpoints: &policy_endpoints,
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("blueprint groups must compile without collision");

        // Direct invocation of build_blueprint_policy_inner also disambiguates collisions.
        let raw = vec![make_ep("ep-x2", "Xbox", Some("n1"), Some("hk2"))];
        let (out, _) = build_blueprint_policy_inner(&raw, None, false);
        assert_eq!(out[0].id, "ep-x2");
        assert_eq!(out[0].name, "Xbox-node");
    }

    #[test]
    fn direct_blueprint_policy_disambiguates_chains_deterministically_and_idempotently() {
        let raw = vec![
            make_ep("ep-b", "Xbox", Some("n1"), Some("hk2")),
            make_ep("ep-a", "Xbox", Some("n1"), Some("hk2")),
            make_ep("ep-us", "us2-ss", Some("n2"), Some("us2")),
        ];
        let (out1, groups1) = build_blueprint_policy_inner(&raw, None, true);
        let names1: BTreeMap<&str, &str> = out1
            .iter()
            .map(|ep| (ep.id.as_str(), ep.name.as_str()))
            .collect();
        assert_eq!(names1.get("ep-a"), Some(&"Xbox-node"));
        assert_eq!(names1.get("ep-b"), Some(&"Xbox-node-2"));
        assert_eq!(names1.get("ep-a-chain"), Some(&"Xbox-node-chain"));
        assert_eq!(names1.get("ep-b-chain"), Some(&"Xbox-node-2-chain"));

        let policy_endpoints1: Vec<PolicyEndpoint> = out1
            .iter()
            .map(|ep| PolicyEndpoint {
                id: ep.id.clone(),
                name: ep.name.clone(),
            })
            .collect();
        CompiledGroups::compile_with_locks(
            &groups1,
            &BTreeMap::new(),
            &BTreeMap::new(),
            PolicyContext {
                endpoints: &policy_endpoints1,
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("first blueprint pass must compile");

        let (out2, groups2) = build_blueprint_policy_inner(&out1, None, true);
        let seq1: Vec<(&str, &str)> = out1
            .iter()
            .map(|ep| (ep.id.as_str(), ep.name.as_str()))
            .collect();
        let seq2: Vec<(&str, &str)> = out2
            .iter()
            .map(|ep| (ep.id.as_str(), ep.name.as_str()))
            .collect();
        assert_eq!(seq2, seq1);
        assert_eq!(groups2.len(), groups1.len());

        let policy_endpoints2: Vec<PolicyEndpoint> = out2
            .iter()
            .map(|ep| PolicyEndpoint {
                id: ep.id.clone(),
                name: ep.name.clone(),
            })
            .collect();
        CompiledGroups::compile_with_locks(
            &groups2,
            &BTreeMap::new(),
            &BTreeMap::new(),
            PolicyContext {
                endpoints: &policy_endpoints2,
                selected_endpoint: None,
                legacy_server: false,
            },
        )
        .expect("second blueprint pass must compile");
    }

    #[test]
    fn verbose_default_matcher_preserves_custom_tags_with_similar_suffix() {
        let mut eps = vec![
            make_ep("e1", "backup-vless-vision-e1", Some("n1"), Some("hk2")),
            make_ep("e2", "my-backup-vless-vision-e2", Some("n1"), Some("hk2")),
        ];
        eps[0].server.transport = TransportConfig::Reality {
            server_name: "sni.example".to_owned(),
            server_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            private_key: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".to_owned(),
            short_id: "0102".to_owned(),
            path: "/xp-xhttp".to_owned(),
            uuid: "11111111-2222-3333-4444-555555555555".to_owned(),
        };
        eps[1].server.transport = eps[0].server.transport.clone();
        shorten_projection_default_names(&mut eps, &BTreeSet::new());
        assert_eq!(eps[0].name, "backup-vless-vision-e1");
        assert_eq!(eps[1].name, "my-backup-vless-vision-e2");
    }

    #[test]
    fn remap_endpoint_references_preserves_name_based_refs_after_rename() {
        let old = vec![make_ep(
            "ep1",
            "CC-hk2-vless-vision-ep1",
            Some("n1"),
            Some("hk2"),
        )];
        let mut cfg: crate::config::ClientConfig = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "tun": {"name": "xp0", "mtu": 1420},
            "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
            "dns": {"upstream": "1.1.1.1:53", "cache_entries": 512}
        }))
        .expect("config");
        cfg.endpoints = vec![make_ep("ep1", "hk2-reality", Some("n1"), Some("hk2"))];
        cfg.routing
            .group_selections
            .insert("GLOBAL".to_owned(), "CC-hk2-vless-vision-ep1".to_owned());
        cfg.routing
            .group_locks
            .insert("Auto".to_owned(), "CC-hk2-vless-vision-ep1".to_owned());
        cfg.routing
            .rules
            .push("DOMAIN,a.example,CC-hk2-vless-vision-ep1".to_owned());
        crate::daemon_util::remap_endpoint_references(&mut cfg, &old);
        assert_eq!(
            cfg.routing
                .group_selections
                .get("GLOBAL")
                .map(String::as_str),
            Some("ep1")
        );
        assert_eq!(
            cfg.routing.group_locks.get("Auto").map(String::as_str),
            Some("ep1")
        );
        assert_eq!(cfg.routing.rules, vec!["DOMAIN,a.example,ep1"]);
    }
}
