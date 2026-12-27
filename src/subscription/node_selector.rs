use super::*;

pub(super) fn inject_mihomo_default(
    groups: &mut Vec<serde_yaml::Value>,
    landing_groups: &[String],
    direct_access_names: &[String],
    include_region_groups: bool,
) {
    let mut proxies = node_selector_proxy_names(landing_groups, include_region_groups);
    proxies.extend(direct_access_names.iter().cloned());
    proxies.push("💎 高质量".to_string());
    inject_node_selector_groups(groups, proxies, !landing_groups.is_empty());
}

pub(super) fn inject_mihomo_provider(
    groups: &mut Vec<serde_yaml::Value>,
    landing_groups: &[String],
    provider_values: &[serde_yaml::Value],
    direct_access_names: &[String],
    include_region_groups: bool,
) {
    let mut node_selector = mihomo_select_group("🚀 节点选择", false, {
        let mut proxies = node_selector_proxy_names(landing_groups, include_region_groups);
        proxies.push("💎 高质量".to_string());
        proxies
    });
    if !direct_access_names.is_empty() {
        let serde_yaml::Value::Mapping(map) = &mut node_selector else {
            unreachable!("select group helper must return a mapping");
        };
        map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        map.insert(
            serde_yaml::Value::String("filter".to_string()),
            serde_yaml::Value::String(exact_proxy_names_filter(direct_access_names)),
        );
    }
    groups.push(node_selector);
    let mut fallback_proxies = vec!["🚀 节点选择".to_string()];
    if !direct_access_names.is_empty() {
        fallback_proxies.push("🤯 落地".to_string());
    }
    fallback_proxies.push("🤯 All".to_string());
    fallback_proxies.push("DIRECT".to_string());
    groups.push(mihomo_fallback_group("💎 节点选择", true, fallback_proxies));
}

/// Direct access proxies a selector may expose: Reality and Hysteria2.
///
/// SS2022 direct proxies stay out of the high-quality and node-selector entries
/// by design; chains are handled by the landing groups instead.
pub(super) fn provider_direct_access_names(
    proxy_name_set: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut names = proxy_name_set
        .iter()
        .filter_map(|name| {
            let (kind, base) = classify_proxy_ref_name(name)?;
            matches!(kind, ProxyRefKind::Reality | ProxyRefKind::Hy2)
                .then_some((base, name.clone()))
        })
        .collect::<Vec<_>>();
    names.sort();
    names.into_iter().map(|(_, name)| name).collect()
}

fn node_selector_proxy_names(
    landing_groups: &[String],
    include_region_groups: bool,
) -> Vec<String> {
    let mut proxies = if include_region_groups {
        default_region_wrapper_group_names().collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    proxies.extend(landing_groups.iter().cloned());
    proxies
}

fn inject_node_selector_groups(
    groups: &mut Vec<serde_yaml::Value>,
    proxies: Vec<String>,
    has_access_points: bool,
) {
    groups.push(mihomo_select_group("🚀 节点选择", false, proxies));
    let mut fallback_proxies = vec!["🚀 节点选择".to_string()];
    if has_access_points {
        fallback_proxies.push("🤯 落地".to_string());
    }
    fallback_proxies.push("🤯 All".to_string());
    fallback_proxies.push("DIRECT".to_string());
    groups.push(mihomo_fallback_group("💎 节点选择", true, fallback_proxies));
}
