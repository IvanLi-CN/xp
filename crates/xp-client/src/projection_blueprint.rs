//! Built-in public blueprint policy groups, rules, and rule-providers for `/xp-client`.
//!
//! Only public rule-provider lists are embedded here; private user rule-sets never enter
//! this repository.

use crate::config::{Endpoint, TransportConfig};
use crate::fetch::FetchOptions;
use crate::fetch_proxy::ExternalFetcher;
use crate::policy_groups::{GroupType, ProxyGroup, is_reserved_group_name};
use crate::routing::{MAX_RULE_SET_ENTRIES, RuleProvider, RuleProviderBehavior};
use crate::subscription::subscription_providers::{
    DEFAULT_GEOIP_MMDB_URL, MAX_PROVIDER_TOTAL_BYTES, extract_geoip_tables_from_mmdb,
    parse_rule_provider_payload,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::task::JoinSet;

const DEFAULT_TEST_URL: &str = "https://www.gstatic.com/generate_204";
const NODE_GROUP_INTERVAL_SECS: u64 = 60;
const OUTER_GROUP_INTERVAL_SECS: u64 = 300;
const PROBE_TIMEOUT_MS: u64 = 4_000;
const NODE_GROUP_MAX_FAILED_TIMES: u32 = 3;
const OUTER_GROUP_MAX_FAILED_TIMES: u32 = 5;
const URL_TEST_TOLERANCE_MS: u32 = 50;
const PROVIDER_FETCH_CONCURRENCY: usize = 6;

const ACL4SSR_BASE: &str =
    "https://raw.githubusercontent.com/ACL4SSR/ACL4SSR/master/Clash/Providers/";
const BM7_BASE: &str =
    "https://raw.githubusercontent.com/blackmatrix7/ios_rule_script/master/rule/Clash/";
const BILIBILI_PCDN_URL: &str =
    "https://raw.githubusercontent.com/elysias123/bilibili-rule/refs/heads/main/bilibili-pcdn.yaml";

struct ProviderSpec {
    name: &'static str,
    behavior: RuleProviderBehavior,
    url_suffix: &'static str,
    base: ProviderBase,
}

#[derive(Clone, Copy)]
enum ProviderBase {
    Acl4ssr,
    Bm7,
    Full,
}

const PUBLIC_RULE_PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        name: "LocalAreaNetwork",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "LocalAreaNetwork.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "UnBan",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "UnBan.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "BanAD",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "BanAD.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "BanProgramAD",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "BanProgramAD.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "GoogleFCM",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Ruleset/GoogleFCM.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "GoogleCN",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Ruleset/GoogleCN.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "Microsoft",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Ruleset/Microsoft.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "Apple",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Ruleset/Apple.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "Telegram",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Ruleset/Telegram.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "SteamCN",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "SteamCN/SteamCN.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Steam",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Steam/Steam.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "ProxyGFWlist",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "ProxyGFWlist.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "ProxyLite",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "ProxyLite.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "ProxyMedia",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "ProxyMedia.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "ChinaDomain",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "ChinaDomain.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "ChinaCompanyIp",
        behavior: RuleProviderBehavior::Ipcidr,
        url_suffix: "ChinaCompanyIp.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "STUN",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "STUN/STUN.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "GitHub",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Ruleset/Github.yaml",
        base: ProviderBase::Acl4ssr,
    },
    ProviderSpec {
        name: "GitLab",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "GitLab/GitLab.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Npmjs",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Npmjs/Npmjs.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Docker",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Docker/Docker.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Jfrog",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Jfrog/Jfrog.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Jsdelivr",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Jsdelivr/Jsdelivr.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Jetbrains",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Jetbrains/Jetbrains.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "SourceForge",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "SourceForge/SourceForge.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Stackexchange",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Stackexchange/Stackexchange.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "DigitalOcean",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "DigitalOcean/DigitalOcean.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Python",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Python/Python.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Unity",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Unity/Unity.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "Spotify",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: "Spotify/Spotify.yaml",
        base: ProviderBase::Bm7,
    },
    ProviderSpec {
        name: "BilibiliPcdn",
        behavior: RuleProviderBehavior::Classical,
        url_suffix: BILIBILI_PCDN_URL,
        base: ProviderBase::Full,
    },
];

const PUBLIC_BLUEPRINT_RULES: &[&str] = &[
    "DOMAIN-SUFFIX,bingparachute.com,Ⓜ️ 微软服务",
    "DOMAIN-KEYWORD,codeium,👨‍💻 Dev",
    "DOMAIN-KEYWORD,marscode,👨‍💻 Dev",
    "DOMAIN-SUFFIX,cn.bing.com,REJECT",
    "DOMAIN-SUFFIX,region1.v2.argotunnel.com,💎 节点选择",
    "DOMAIN-SUFFIX,region2.v2.argotunnel.com,💎 节点选择",
    "RULE-SET,LocalAreaNetwork,🎯 全球直连",
    "RULE-SET,UnBan,🎯 全球直连",
    "RULE-SET,BanAD,🛑 全球拦截",
    "RULE-SET,BanProgramAD,🍃 应用净化",
    "RULE-SET,GoogleFCM,📢 谷歌FCM",
    "RULE-SET,GoogleCN,🎯 全球直连",
    "RULE-SET,Microsoft,Ⓜ️ 微软服务",
    "RULE-SET,Steam,🎮 Steam",
    "RULE-SET,SteamCN,🎮 Steam CN",
    "RULE-SET,Spotify,🎶 Spotify",
    "RULE-SET,BilibiliPcdn,🛑 全球拦截",
    "RULE-SET,Apple,🍎 苹果服务",
    "RULE-SET,Telegram,📲 电报信息",
    "RULE-SET,ProxyLite,💎 节点选择",
    "RULE-SET,ProxyMedia,🌍 国外媒体",
    "RULE-SET,ChinaDomain,🎯 全球直连",
    "RULE-SET,ChinaCompanyIp,🎯 全球直连",
    "RULE-SET,STUN,💥 STUN",
    "AND,((DST-PORT,22),(GEOIP,CN)),🎯 全球直连",
    "DST-PORT,22,💎 高质量",
    "RULE-SET,GitHub,👨‍💻 Dev",
    "RULE-SET,GitLab,👨‍💻 Dev",
    "RULE-SET,Npmjs,👨‍💻 Dev",
    "RULE-SET,Docker,👨‍💻 Dev",
    "RULE-SET,Jfrog,👨‍💻 Dev",
    "RULE-SET,Jsdelivr,👨‍💻 Dev",
    "RULE-SET,Jetbrains,👨‍💻 Dev",
    "RULE-SET,SourceForge,👨‍💻 Dev",
    "RULE-SET,Stackexchange,👨‍💻 Dev",
    "RULE-SET,DigitalOcean,👨‍💻 Dev",
    "RULE-SET,Python,👨‍💻 Dev",
    "RULE-SET,Unity,👨‍💻 Dev",
    "SRC-PORT,9993,🎯 全球直连",
    "DST-PORT,9993,🎯 全球直连",
    "DST-PORT,3478,🎯 全球直连",
    "GEOIP,CN,🎯 全球直连",
    "DOMAIN-SUFFIX,akamaized.net,💎 节点选择",
    "DOMAIN-SUFFIX,app-measurement.com,💎 节点选择",
    "RULE-SET,ProxyGFWlist,💎 节点选择",
    "MATCH,🐟 漏网之鱼",
];

fn provider_url(spec: &ProviderSpec) -> String {
    match spec.base {
        ProviderBase::Acl4ssr => format!("{ACL4SSR_BASE}{}", spec.url_suffix),
        ProviderBase::Bm7 => format!("{BM7_BASE}{}", spec.url_suffix),
        ProviderBase::Full => spec.url_suffix.to_owned(),
    }
}

pub(crate) fn blueprint_rules() -> Vec<String> {
    PUBLIC_BLUEPRINT_RULES
        .iter()
        .map(|line| (*line).to_owned())
        .collect()
}

fn protocol_priority(transport: &TransportConfig) -> u8 {
    match transport {
        TransportConfig::Reality { .. } => 0,
        TransportConfig::Hysteria2 { .. } => 1,
        TransportConfig::Ss2022 { .. } => 2,
    }
}

fn normalized_server_host(address: &str) -> String {
    let trimmed = address.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((host, _)) = rest.split_once(']')
    {
        return host.to_ascii_lowercase();
    }
    match trimmed.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => host.to_ascii_lowercase(),
        _ => trimmed.to_ascii_lowercase(),
    }
}

fn fallback_node_label(host: &str) -> String {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_owned();
    }
    let label = host
        .split('.')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(host)
        .trim();
    if label.is_empty() {
        "node".to_owned()
    } else {
        label.to_owned()
    }
}

fn short_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    hex::encode(&digest[..3])
}

fn unique_node_group_name(
    base_label: &str,
    node_key: &str,
    used_names: &mut BTreeSet<String>,
) -> String {
    let candidate = format!("🛬 {base_label}");
    if !is_reserved_group_name(&candidate) && used_names.insert(candidate.clone()) {
        return candidate;
    }
    let hashed = format!("🛬 {base_label}-{}", short_hash(node_key));
    if !is_reserved_group_name(&hashed) && used_names.insert(hashed.clone()) {
        return hashed;
    }
    let mut seq = 2usize;
    loop {
        let numbered = format!("🛬 {base_label}-{seq}");
        if !is_reserved_group_name(&numbered) && used_names.insert(numbered.clone()) {
            return numbered;
        }
        seq += 1;
    }
}

fn select_group(name: &str, proxies: Vec<String>, default_selected: Option<String>) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind: GroupType::Select,
        proxies,
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }
}

fn fallback_group(
    name: &str,
    hidden: bool,
    interval_secs: u64,
    max_failed_times: u32,
    proxies: Vec<String>,
) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind: GroupType::Fallback,
        proxies,
        url: Some(DEFAULT_TEST_URL.to_owned()),
        interval: Some(interval_secs),
        tolerance: Some(0),
        timeout: Some(PROBE_TIMEOUT_MS),
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: Some(max_failed_times),
        hidden,
        disable_udp: false,
    }
}

fn url_test_group(name: &str, hidden: bool, proxies: Vec<String>) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind: GroupType::UrlTest,
        proxies,
        url: Some(DEFAULT_TEST_URL.to_owned()),
        interval: Some(OUTER_GROUP_INTERVAL_SECS),
        tolerance: Some(URL_TEST_TOLERANCE_MS),
        timeout: Some(PROBE_TIMEOUT_MS),
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden,
        disable_udp: false,
    }
}

fn extended_business_members(prefix: &[&str], endpoint_ids: &[String]) -> Vec<String> {
    let mut members: Vec<String> = prefix.iter().map(|name| (*name).to_owned()).collect();
    members.extend(endpoint_ids.iter().cloned());
    members
}

/// Synthesizes the public blueprint policy hierarchy grouped by `node_id` (or host fallback).
pub(crate) fn build_blueprint_groups(
    endpoints: &[Endpoint],
    preferred_selected: Option<&str>,
) -> Vec<ProxyGroup> {
    if endpoints.is_empty() {
        return Vec::new();
    }
    let mut grouped: BTreeMap<String, (String, Vec<&Endpoint>)> = BTreeMap::new();
    for endpoint in endpoints {
        let node_key = endpoint
            .node_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| format!("id:{id}"))
            .unwrap_or_else(|| {
                let host = normalized_server_host(&endpoint.server.address);
                format!("host:{host}")
            });
        let label = endpoint
            .node_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let host = normalized_server_host(&endpoint.server.address);
                fallback_node_label(&host)
            });
        grouped
            .entry(node_key)
            .or_insert_with(|| (label, Vec::new()))
            .1
            .push(endpoint);
    }

    let mut used_names: BTreeSet<String> = endpoints
        .iter()
        .flat_map(|ep| [ep.id.clone(), ep.name.clone()])
        .collect();
    let mut nodes: Vec<(String, String, Vec<String>)> = Vec::with_capacity(grouped.len());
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
        let ids = eps.into_iter().map(|ep| ep.id.clone()).collect();
        nodes.push((label, group_name, ids));
    }
    nodes.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));

    let node_group_names: Vec<String> = nodes.iter().map(|(_, name, _)| name.clone()).collect();
    let mut all_endpoint_ids: Vec<String> = Vec::with_capacity(endpoints.len());
    let mut preferred_node_group: Option<String> = None;
    for (_, group_name, ids) in &nodes {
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

    let mut groups = Vec::with_capacity(nodes.len() + 30);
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
    for (_, group_name, ids) in nodes {
        groups.push(fallback_group(
            &group_name,
            false,
            NODE_GROUP_INTERVAL_SECS,
            NODE_GROUP_MAX_FAILED_TIMES,
            ids,
        ));
    }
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
    groups
}

const BLUEPRINT_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Rebuilds the projection blueprint policy against the validated `endpoints` slice so an
/// endpoint rejected by `usable_endpoints` never leaves dangling member ids in blueprint groups
/// and an all-rejected set degrades cleanly to the stopped empty-projection state.
pub(crate) fn sync_projection_blueprint(
    config: &mut crate::config::ClientConfig,
    endpoints: &[Endpoint],
) {
    let Some(projection) = config.projection.as_ref() else {
        return;
    };
    if endpoints.is_empty() {
        if config.routing.mode != crate::routing::RoutingMode::Direct {
            config.routing.mode = crate::routing::RoutingMode::Global;
            config.routing.group_selections.clear();
        } else {
            config
                .routing
                .group_selections
                .retain(|name, _| name == "GLOBAL");
        }
        config.routing.group_locks.clear();
        config.routing.subscription_rules.clear();
        config.routing.proxy_groups.clear();
        config.routing.rule_providers.clear();
        config.routing.geoip.clear();
        config.routing.sub_rules.clear();
        return;
    }
    let preferred_ref = (!projection.preferred_selected.is_empty())
        .then_some(projection.preferred_selected.as_str());
    let groups = build_blueprint_groups(endpoints, preferred_ref);
    let names: BTreeSet<&str> = groups.iter().map(|group| group.name.as_str()).collect();
    let dynamic_names: BTreeSet<&str> = groups
        .iter()
        .filter(|group| {
            matches!(
                group.kind,
                GroupType::UrlTest | GroupType::Fallback | GroupType::LoadBalance
            )
        })
        .map(|group| group.name.as_str())
        .collect();
    config
        .routing
        .group_selections
        .retain(|name, _| name == "GLOBAL" || names.contains(name.as_str()));
    config
        .routing
        .group_locks
        .retain(|name, _| dynamic_names.contains(name.as_str()));
    config.routing.proxy_groups = groups;
}

/// Merges newly fetched blueprint `rule_providers` into an existing projection cache while
/// enforcing `MAX_RULE_SET_ENTRIES` across the combined map so partial refreshes never fail
/// routing validation.
pub(crate) fn merge_projection_rule_providers(
    existing: &mut BTreeMap<String, RuleProvider>,
    incoming: BTreeMap<String, RuleProvider>,
) {
    let mut merged = BTreeMap::new();
    let mut total_entries = 0usize;
    for (name, provider) in incoming {
        let next = total_entries.saturating_add(provider.payload.len());
        if next > MAX_RULE_SET_ENTRIES {
            continue;
        }
        total_entries = next;
        merged.insert(name, provider);
    }
    for (name, provider) in std::mem::take(existing) {
        if merged.contains_key(&name) {
            continue;
        }
        let next = total_entries.saturating_add(provider.payload.len());
        if next > MAX_RULE_SET_ENTRIES {
            continue;
        }
        total_entries = next;
        merged.insert(name, provider);
    }
    *existing = merged;
}

/// Fetches the 31 public rule-providers and `CN` GeoIP table using direct-first with
/// automatic fallback through the newly imported proxy endpoints.
pub(crate) async fn resolve_blueprint_resources(
    endpoints: &[Endpoint],
    fetch_options: &FetchOptions,
    skipped: &mut Vec<String>,
) -> (
    Option<BTreeMap<String, RuleProvider>>,
    Option<BTreeMap<String, Vec<String>>>,
) {
    let fetcher = Arc::new(
        ExternalFetcher::new(public_headers(), fetch_options.clone(), endpoints.to_vec())
            .with_overall_timeout(BLUEPRINT_RESOLVE_TIMEOUT),
    );
    let rule_providers = fetch_public_providers(
        Arc::clone(&fetcher),
        &public_providers(),
        ProviderLimits::default(),
        skipped,
    )
    .await;
    let geoip = if fetcher.is_expired() {
        skipped.push("blueprint geoip fetch skipped: overall timeout reached".to_owned());
        None
    } else {
        match fetch_cn_geoip(&fetcher).await {
            Ok(map) => Some(map),
            Err(err) => {
                skipped.push(format!("blueprint geoip fetch failed: {err:#}"));
                None
            }
        }
    };
    (rule_providers, geoip)
}

/// Headers for public resource fetches. They never carry the XP client identity: the
/// blueprint lists live on third-party hosts that must not learn which cluster asked.
fn public_headers() -> Vec<(String, String)> {
    vec![("user-agent".to_owned(), "xp-client".to_owned())]
}

struct PublicProvider {
    name: String,
    behavior: RuleProviderBehavior,
    url: String,
}

fn public_providers() -> Vec<PublicProvider> {
    PUBLIC_RULE_PROVIDERS
        .iter()
        .map(|spec| PublicProvider {
            name: spec.name.to_owned(),
            behavior: spec.behavior,
            url: provider_url(spec),
        })
        .collect()
}

#[derive(Clone, Copy)]
struct ProviderLimits {
    total_bytes: usize,
    total_entries: usize,
}

impl Default for ProviderLimits {
    fn default() -> Self {
        Self {
            total_bytes: MAX_PROVIDER_TOTAL_BYTES,
            total_entries: MAX_RULE_SET_ENTRIES,
        }
    }
}

async fn fetch_public_providers(
    fetcher: Arc<ExternalFetcher>,
    providers: &[PublicProvider],
    limits: ProviderLimits,
    skipped: &mut Vec<String>,
) -> Option<BTreeMap<String, RuleProvider>> {
    let mut resolved = BTreeMap::new();
    let mut total_bytes = 0usize;
    let mut total_entries = 0usize;
    let mut index = 0usize;
    while index < providers.len() {
        if fetcher.is_expired() {
            skipped.push("blueprint rule-providers stopped: overall timeout reached".to_owned());
            break;
        }
        let remaining = limits.total_bytes.saturating_sub(total_bytes);
        let end = (index + PROVIDER_FETCH_CONCURRENCY).min(providers.len());
        let chunk = &providers[index..end];
        let per_fetch = (remaining / chunk.len()).min(crate::fetch::MAX_SUBSCRIPTION_BYTES);
        if per_fetch == 0 {
            skipped.push(format!(
                "blueprint rule-providers hit {} byte cap",
                limits.total_bytes
            ));
            break;
        }
        let mut tasks = JoinSet::new();
        for spec in chunk {
            let name = spec.name.clone();
            let behavior = spec.behavior;
            let url = spec.url.clone();
            let fetcher = Arc::clone(&fetcher);
            tasks.spawn(async move {
                let res = fetcher.fetch_text_bounded(&url, per_fetch).await;
                (name, behavior, res)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            let (name, behavior, res) = match joined {
                Ok(item) => item,
                Err(err) => {
                    skipped.push(format!("blueprint rule-provider task failed: {err}"));
                    continue;
                }
            };
            let body = match res {
                Ok(body) => body,
                Err(err) => {
                    skipped.push(format!("blueprint rule-provider '{name}' skipped: {err:#}"));
                    continue;
                }
            };
            let Some(next_bytes) = total_bytes.checked_add(body.len()) else {
                skipped.push(format!(
                    "blueprint rule-provider '{name}' skipped: total size overflow"
                ));
                continue;
            };
            if next_bytes > limits.total_bytes {
                skipped.push(format!(
                    "blueprint rule-provider '{name}' skipped: \
                     exceeds {} byte cap",
                    limits.total_bytes
                ));
                continue;
            }
            let payload = match parse_rule_provider_payload(&body) {
                Ok(payload) => payload,
                Err(err) => {
                    skipped.push(format!(
                        "blueprint rule-provider '{name}' skipped: parse failed: {err:#}"
                    ));
                    continue;
                }
            };
            let Some(next_entries) = total_entries.checked_add(payload.len()) else {
                skipped.push(format!(
                    "blueprint rule-provider '{name}' skipped: entry count overflow"
                ));
                continue;
            };
            if next_entries > limits.total_entries {
                skipped.push(format!(
                    "blueprint rule-provider '{name}' skipped: \
                     exceeds {} entry limit",
                    limits.total_entries
                ));
                continue;
            }
            total_bytes = next_bytes;
            total_entries = next_entries;
            resolved.insert(name, RuleProvider { behavior, payload });
        }
        index = end;
    }
    (!resolved.is_empty()).then_some(resolved)
}

async fn fetch_cn_geoip(
    fetcher: &ExternalFetcher,
) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let bytes = fetcher.fetch_geoip_bytes(DEFAULT_GEOIP_MMDB_URL).await?;
    let countries = BTreeSet::from(["cn".to_owned()]);
    extract_geoip_tables_from_mmdb(&bytes, &countries)
}

#[cfg(test)]
#[path = "projection_blueprint_tests.rs"]
mod tests;
