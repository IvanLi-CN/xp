use base64::Engine as _;
use rand::RngCore;
use regex::Regex;
use reqwest::Url;

use crate::{
    credentials,
    domain::{Endpoint, EndpointKind, Node, User},
    managed_default_endpoints::managed_default_vless_endpoint,
    protocol::{
        Hysteria2EndpointMeta, Hysteria2TlsMode, MihomoSmuxConfig,
        SS2022_METHOD_2022_BLAKE3_AES_128_GCM, Ss2022EndpointMeta, VLESS_XHTTP_PATH,
        VlessRealityTransport, ss2022_password,
    },
    state::{
        NodeEgressProbeState, NodeSubscriptionRegion, NodeUserEndpointMembership, UserMihomoProfile,
    },
};

mod clash_proxy;
use clash_proxy::{
    ClashHysteria2Proxy, ClashProxy, ClashRealityOpts, ClashSsProxy, ClashVlessProxy,
    mihomo_smux_config, mihomo_vless_transport_config, mihomo_xhttp_share_extra_json,
};
mod mihomo_relay;
use mihomo_relay::{
    MihomoRelayGroup, attach_mihomo_relay_candidates, build_mihomo_relay_groups,
    inject_mihomo_relay_groups,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionError {
    MembershipUserMismatch {
        expected_user_id: String,
        got_user_id: String,
    },
    MissingEndpoint {
        endpoint_id: String,
    },
    MissingNode {
        node_id: String,
        endpoint_id: String,
    },
    EmptyNodeAccessHost {
        node_id: String,
        endpoint_id: String,
    },
    CredentialDerive {
        reason: String,
    },
    Ss2022UnsupportedMethod {
        endpoint_id: String,
        got_method: String,
    },
    InvalidEndpointMetaVless {
        endpoint_id: String,
        reason: String,
    },
    InvalidEndpointMetaHysteria2 {
        endpoint_id: String,
        reason: String,
    },
    Hysteria2MissingPin {
        endpoint_id: String,
    },
    YamlSerialize {
        reason: String,
    },
    VlessRealityServerNamesEmpty {
        endpoint_id: String,
    },
    VlessRealityMissingActiveShortId {
        endpoint_id: String,
    },
    MihomoMixinParse {
        reason: String,
    },
    MihomoMixinRootNotMapping,
    MihomoExtraProxiesParse {
        reason: String,
    },
    MihomoExtraProxiesRootNotSequence,
    MihomoExtraProxyConflict {
        name: String,
    },
    MihomoExtraProxyProvidersParse {
        reason: String,
    },
    MihomoExtraProxyProvidersRootNotMapping,
    MihomoExtraProxyProviderConflict {
        name: String,
    },
    MihomoReservedProxyNameConflict {
        name: String,
    },
    MihomoReservedProxyProviderNameConflict {
        name: String,
    },
    MihomoInvalidFinalConfigReference {
        site: String,
        target: String,
        kind: &'static str,
    },
    MihomoProxyNameMissing {
        index: usize,
    },
    MihomoProxyNameNotString {
        index: usize,
    },
    MihomoExternalResourceMirrorInvalid {
        kind: String,
        name: String,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MihomoExternalResourceMode {
    Direct,
    Mirror,
}

impl std::fmt::Display for SubscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MembershipUserMismatch {
                expected_user_id,
                got_user_id,
            } => write!(
                f,
                "membership user mismatch: expected_user_id={expected_user_id} got_user_id={got_user_id}"
            ),
            Self::MissingEndpoint { endpoint_id } => {
                write!(f, "endpoint not found: endpoint_id={endpoint_id}")
            }
            Self::MissingNode {
                node_id,
                endpoint_id,
            } => write!(
                f,
                "node not found: node_id={node_id} (endpoint_id={endpoint_id})"
            ),
            Self::EmptyNodeAccessHost {
                node_id,
                endpoint_id,
            } => write!(
                f,
                "node access_host is empty: node_id={node_id} (endpoint_id={endpoint_id})"
            ),
            Self::CredentialDerive { reason } => write!(f, "credential derivation error: {reason}"),
            Self::Ss2022UnsupportedMethod {
                endpoint_id,
                got_method,
            } => write!(
                f,
                "unsupported ss2022 method: {got_method} (endpoint_id={endpoint_id})"
            ),
            Self::InvalidEndpointMetaVless {
                endpoint_id,
                reason,
            } => {
                write!(
                    f,
                    "invalid vless endpoint meta: endpoint_id={endpoint_id}: {reason}"
                )
            }
            Self::InvalidEndpointMetaHysteria2 {
                endpoint_id,
                reason,
            } => {
                write!(
                    f,
                    "invalid hysteria2 endpoint meta: endpoint_id={endpoint_id}: {reason}"
                )
            }
            Self::Hysteria2MissingPin { endpoint_id } => write!(
                f,
                "hysteria2 self-signed endpoint is missing a certificate pin: \
                 endpoint_id={endpoint_id}"
            ),
            Self::YamlSerialize { reason } => write!(f, "clash yaml serialize error: {reason}"),
            Self::VlessRealityServerNamesEmpty { endpoint_id } => write!(
                f,
                "vless reality server_names is empty: endpoint_id={endpoint_id}"
            ),
            Self::VlessRealityMissingActiveShortId { endpoint_id } => write!(
                f,
                "vless reality active_short_id is missing/empty: endpoint_id={endpoint_id}"
            ),
            Self::MihomoMixinParse { reason } => {
                write!(f, "mihomo mixin yaml parse error: {reason}")
            }
            Self::MihomoMixinRootNotMapping => {
                write!(f, "mihomo mixin yaml root must be a mapping")
            }
            Self::MihomoExtraProxiesParse { reason } => {
                write!(f, "mihomo extra_proxies_yaml parse error: {reason}")
            }
            Self::MihomoExtraProxiesRootNotSequence => {
                write!(f, "mihomo extra_proxies_yaml root must be a sequence")
            }
            Self::MihomoExtraProxyConflict { name } => {
                write!(
                    f,
                    "mihomo proxy name conflict while normalizing legacy profile: {name}"
                )
            }
            Self::MihomoExtraProxyProvidersParse { reason } => {
                write!(f, "mihomo extra_proxy_providers_yaml parse error: {reason}")
            }
            Self::MihomoExtraProxyProvidersRootNotMapping => {
                write!(
                    f,
                    "mihomo extra_proxy_providers_yaml root must be a mapping"
                )
            }
            Self::MihomoExtraProxyProviderConflict { name } => {
                write!(
                    f,
                    "mihomo proxy-provider name conflict while normalizing legacy profile: {name}"
                )
            }
            Self::MihomoReservedProxyNameConflict { name } => {
                write!(
                    f,
                    "mihomo proxy name is reserved by system delivery mode: {name}"
                )
            }
            Self::MihomoReservedProxyProviderNameConflict { name } => {
                write!(
                    f,
                    "mihomo proxy-provider name is reserved by system delivery mode: {name}"
                )
            }
            Self::MihomoInvalidFinalConfigReference { site, target, kind } => {
                write!(
                    f,
                    "mihomo final config has undefined {kind} reference at {site}: {target}"
                )
            }
            Self::MihomoProxyNameMissing { index } => {
                write!(f, "mihomo proxy name is missing at index={index}")
            }
            Self::MihomoProxyNameNotString { index } => {
                write!(f, "mihomo proxy name must be string at index={index}")
            }
            Self::MihomoExternalResourceMirrorInvalid { kind, name, reason } => {
                write!(
                    f,
                    "mihomo external resource is not mirrorable ({kind}:{name}): {reason}"
                )
            }
        }
    }
}

impl std::error::Error for SubscriptionError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubscriptionItem {
    sort_key: SubscriptionSortKey,
    raw_uri: String,
    clash_proxy: ClashProxy,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SubscriptionSortKey {
    name: String,
    kind: &'static str,
    endpoint_id: String,
}

fn endpoint_kind_key(kind: &EndpointKind) -> &'static str {
    match kind {
        EndpointKind::VlessRealityVisionTcp => "vless_reality_vision_tcp",
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => "ss2022_2022_blake3_aes_128_gcm",
        EndpointKind::Hysteria2 => "hysteria2",
    }
}

fn pick_server_name<'a, R: RngCore + ?Sized>(
    server_names: &'a [String],
    rng: &mut R,
) -> Option<&'a str> {
    if server_names.is_empty() {
        return None;
    }
    // Prefer deterministic selection when an RNG is injected (tests), while remaining
    // unpredictable with `thread_rng()` in production.
    let idx = (rng.next_u64() as usize) % server_names.len();
    Some(server_names[idx].as_str())
}

pub fn build_raw_lines(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<Vec<String>, SubscriptionError> {
    let items = build_items(cluster_ca_key_pem, user, memberships, endpoints, nodes)?;
    Ok(items.into_iter().map(|i| i.raw_uri).collect())
}

pub fn build_raw_text(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<String, SubscriptionError> {
    let lines = build_raw_lines(cluster_ca_key_pem, user, memberships, endpoints, nodes)?;
    Ok(join_lines_with_trailing_newline(&lines))
}

pub fn build_base64(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<String, SubscriptionError> {
    let raw = build_raw_text(cluster_ca_key_pem, user, memberships, endpoints, nodes)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()))
}

pub fn build_clash_yaml(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<String, SubscriptionError> {
    let items = build_items(cluster_ca_key_pem, user, memberships, endpoints, nodes)?;
    let config = ClashConfig {
        proxies: items.into_iter().map(|i| i.clash_proxy).collect(),
    };
    serde_yaml::to_string(&config).map_err(|e| SubscriptionError::YamlSerialize {
        reason: e.to_string(),
    })
}

pub fn build_mihomo_yaml(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    profile: &UserMihomoProfile,
) -> Result<String, SubscriptionError> {
    build_mihomo_yaml_with_node_probes(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &std::collections::BTreeMap::new(),
        profile,
    )
}

pub fn build_mihomo_yaml_with_node_probes(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
    profile: &UserMihomoProfile,
) -> Result<String, SubscriptionError> {
    let mut rng = rand::thread_rng();
    let relay_node_ids = build_mihomo_subscribed_node_ids(user, memberships, endpoints, nodes)?;
    let mut relay_groups =
        build_mihomo_relay_groups(memberships, endpoints, nodes, &relay_node_ids);
    let relay_group_names = collect_mihomo_relay_group_names(&relay_groups);
    let relay_group_by_node_id =
        build_mihomo_relay_group_name_by_node_id(memberships, endpoints, nodes, &relay_node_ids);
    let legacy_relay_ref_migration_map =
        build_mihomo_legacy_relay_ref_migration_map(nodes, &relay_node_ids, node_egress_probes);
    let generated = build_mihomo_generated_proxies(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &relay_group_by_node_id,
        &mut rng,
    )?;
    attach_mihomo_relay_candidates(&mut relay_groups, &generated, nodes, &relay_node_ids);
    let mut root = parse_mixin_mapping(&profile.mixin_yaml)?;
    let mixin_proxies = take_mihomo_proxies_field(&mut root)?;
    let mixin_proxy_providers = take_mihomo_proxy_providers_field(&mut root)?;
    let mut extra_proxies = mixin_proxies;
    extra_proxies.extend(parse_extra_proxies_yaml(&profile.extra_proxies_yaml)?);
    let preserved_custom_relay_group_names =
        collect_custom_relay_group_names(&root, &extra_proxies, &relay_group_names);
    remap_legacy_mihomo_outer_group_references_in_values(
        &mut extra_proxies,
        &legacy_relay_ref_migration_map,
        &preserved_custom_relay_group_names,
        &relay_group_names,
    );
    let preserved_proxy_ref_names = collect_proxy_names(&extra_proxies)?;
    let mut proxy_ref_rename_map =
        build_proxy_reference_rename_map(&root, &generated, &preserved_proxy_ref_names);
    let landing_group_rename_map =
        build_landing_group_reference_rename_map(&root, &generated, &proxy_ref_rename_map);
    let generated_proxy_name_set = collect_top_level_proxy_names(&generated);
    let base_region_map = build_mihomo_base_region_map(nodes, node_egress_probes);
    let (mut merged_proxies, extra_proxy_rename_map) =
        merge_and_rename_proxies(generated, extra_proxies, &relay_group_names)?;
    merge_extra_proxy_reference_rename_map(&mut proxy_ref_rename_map, extra_proxy_rename_map);
    remap_dialer_proxy_references_in_values(&mut merged_proxies, &proxy_ref_rename_map);
    proxy_ref_rename_map.extend(landing_group_rename_map);
    remap_proxy_references_in_mapping(&mut root, &proxy_ref_rename_map);
    remap_legacy_mihomo_outer_group_references(
        &mut root,
        &legacy_relay_ref_migration_map,
        &preserved_custom_relay_group_names,
        &relay_group_names,
    );
    dedupe_proxy_refs_in_mapping(&mut root);
    let proxy_group_order_hints = collect_mihomo_proxy_group_order_hints(&root);
    prune_template_reference_helper_blocks(&mut root);

    let mut provider_map = mixin_proxy_providers;
    merge_proxy_provider_mappings(
        &mut provider_map,
        parse_extra_proxy_providers_yaml(&profile.extra_proxy_providers_yaml)?,
    )?;
    let provider_names = provider_map
        .keys()
        .filter_map(|k| k.as_str().map(|s| s.to_string()))
        .collect::<Vec<_>>();
    let provider_name_set = provider_names
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    root.insert(
        serde_yaml::Value::String("proxies".to_string()),
        serde_yaml::Value::Sequence(std::mem::take(&mut merged_proxies)),
    );
    root.insert(
        serde_yaml::Value::String("proxy-providers".to_string()),
        serde_yaml::Value::Mapping(provider_map),
    );
    let proxy_name_set = root
        .get(serde_yaml::Value::String("proxies".to_string()))
        .and_then(serde_yaml::Value::as_sequence)
        .map(|seq| collect_top_level_proxy_names(seq))
        .unwrap_or_default();
    inject_mihomo_proxy_groups(
        &mut root,
        &provider_names,
        &generated_proxy_name_set,
        &proxy_name_set,
        &base_region_map,
        MihomoRelayInjectionContext {
            relay_groups: &relay_groups,
            relay_group_names: &relay_group_names,
            preserved_custom_relay_group_names: &preserved_custom_relay_group_names,
        },
    );
    expand_mihomo_proxy_group_placeholders(
        &mut root,
        &mihomo_dynamic_region_group_names(&generated_proxy_name_set, &base_region_map),
        &collect_mihomo_landing_group_names(&generated_proxy_name_set),
    );
    // Make the resulting subscription self-contained: avoid leaving template references to
    // providers/proxies that are not present in the final output (e.g. when the admin clears
    // `extra_*` after auto-splitting a full config into the template).
    prune_unknown_proxy_provider_names_in_use_fields(&mut root, &provider_name_set);
    let proxy_group_name_set = collect_proxy_group_names(&root);
    prune_unknown_proxy_names_in_proxies_fields(&mut root, &proxy_name_set, &proxy_group_name_set);
    normalize_user_proxy_group_order(
        &mut root,
        &proxy_group_name_set,
        &generated_proxy_name_set,
        &relay_group_names,
        &proxy_group_order_hints,
    );
    normalize_mihomo_proxy_group_sequence(&mut root, &relay_group_names);
    move_hidden_relay_groups_to_end(&mut root, &relay_group_names);
    dedupe_proxy_refs_in_mapping(&mut root);
    ensure_proxy_groups_have_candidates(&mut root, &provider_name_set);

    serde_yaml::to_string(&serde_yaml::Value::Mapping(root)).map_err(|e| {
        SubscriptionError::YamlSerialize {
            reason: e.to_string(),
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_mihomo_provider_yaml(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    profile: &UserMihomoProfile,
    system_provider_url: &str,
) -> Result<String, SubscriptionError> {
    build_mihomo_provider_yaml_with_node_probes(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &std::collections::BTreeMap::new(),
        profile,
        system_provider_url,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_mihomo_provider_yaml_with_node_probes(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
    profile: &UserMihomoProfile,
    system_provider_url: &str,
) -> Result<String, SubscriptionError> {
    build_mihomo_provider_yaml_with_node_probes_mode(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        node_egress_probes,
        profile,
        system_provider_url,
        MihomoExternalResourceMode::Direct,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_mihomo_provider_yaml_with_node_probes_mode(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
    profile: &UserMihomoProfile,
    system_provider_url: &str,
    external_resource_mode: MihomoExternalResourceMode,
    resource_mirror_base_url: &str,
) -> Result<String, SubscriptionError> {
    let (root, _) = build_mihomo_provider_roots_with_node_probes(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        node_egress_probes,
        profile,
        system_provider_url,
        external_resource_mode,
        resource_mirror_base_url,
    )?;
    serde_yaml::to_string(&serde_yaml::Value::Mapping(root)).map_err(|e| {
        SubscriptionError::YamlSerialize {
            reason: e.to_string(),
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn build_mihomo_provider_roots_with_node_probes(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
    profile: &UserMihomoProfile,
    system_provider_url: &str,
    external_resource_mode: MihomoExternalResourceMode,
    resource_mirror_base_url: &str,
) -> Result<(serde_yaml::Mapping, serde_yaml::Mapping), SubscriptionError> {
    let mut rng = rand::thread_rng();
    let relay_node_ids = build_mihomo_subscribed_node_ids(user, memberships, endpoints, nodes)?;
    let mut relay_groups =
        build_mihomo_relay_groups(memberships, endpoints, nodes, &relay_node_ids);
    let relay_group_names = collect_mihomo_relay_group_names(&relay_groups);
    let relay_group_by_node_id =
        build_mihomo_relay_group_name_by_node_id(memberships, endpoints, nodes, &relay_node_ids);
    let generated = build_mihomo_generated_proxies(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &relay_group_by_node_id,
        &mut rng,
    )?;
    attach_mihomo_relay_candidates(&mut relay_groups, &generated, nodes, &relay_node_ids);
    let generated_proxy_name_set = collect_top_level_proxy_names(&generated);
    let generated_system_provider_name_set = collect_top_level_proxy_names(&generated);
    let reserved_proxy_names =
        mihomo_proxy_reserved_names(&generated_system_provider_name_set, &relay_group_names);
    let base_region_map = build_mihomo_base_region_map(nodes, node_egress_probes);

    let mut root = parse_mixin_mapping(&profile.mixin_yaml)?;
    let mixin_proxies = take_mihomo_proxies_field(&mut root)?;
    let mixin_proxy_providers = take_mihomo_proxy_providers_field(&mut root)?;
    let mut extra_proxies = mixin_proxies;
    extra_proxies.extend(parse_extra_proxies_yaml(&profile.extra_proxies_yaml)?);
    let preserved_custom_relay_group_names =
        collect_custom_relay_group_names(&root, &extra_proxies, &relay_group_names);
    dedupe_proxy_refs_in_mapping(&mut root);
    let proxy_group_order_hints = collect_mihomo_proxy_group_order_hints(&root);
    prune_template_reference_helper_blocks(&mut root);
    let (mut merged_proxies, _) =
        rename_extra_proxies_with_reserved_names(extra_proxies, &reserved_proxy_names)?;

    let mut extra_provider_map = mixin_proxy_providers;
    merge_proxy_provider_mappings(
        &mut extra_provider_map,
        parse_extra_proxy_providers_yaml(&profile.extra_proxy_providers_yaml)?,
    )?;
    if extra_provider_map.contains_key(serde_yaml::Value::String(
        MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
    )) {
        return Err(SubscriptionError::MihomoReservedProxyProviderNameConflict {
            name: MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
        });
    }

    let mut provider_names = vec![MIHOMO_SYSTEM_PROVIDER_NAME.to_string()];
    let mut provider_map = serde_yaml::Mapping::new();
    provider_map.insert(
        serde_yaml::Value::String(MIHOMO_SYSTEM_PROVIDER_NAME.to_string()),
        serde_yaml::Value::Mapping(build_mihomo_system_provider_entry(system_provider_url)),
    );
    for (key, value) in extra_provider_map {
        if let Some(name) = key.as_str() {
            provider_names.push(name.to_string());
        }
        provider_map.insert(key, value);
    }
    let provider_name_set = provider_names
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    root.insert(
        serde_yaml::Value::String("proxies".to_string()),
        serde_yaml::Value::Sequence(std::mem::take(&mut merged_proxies)),
    );
    root.insert(
        serde_yaml::Value::String("proxy-providers".to_string()),
        serde_yaml::Value::Mapping(provider_map),
    );
    rewrite_mihomo_external_resources(
        &mut root,
        external_resource_mode,
        cluster_ca_key_pem,
        resource_mirror_base_url,
    )?;
    inject_mihomo_provider_proxy_groups(
        &mut root,
        &provider_names,
        &generated_proxy_name_set,
        &generated_system_provider_name_set,
        &base_region_map,
        MihomoRelayInjectionContext {
            relay_groups: &relay_groups,
            relay_group_names: &relay_group_names,
            preserved_custom_relay_group_names: &preserved_custom_relay_group_names,
        },
    );
    inject_mihomo_provider_high_quality_access(&mut root, &generated_system_provider_name_set);
    let proxy_group_name_set = collect_proxy_group_names(&root);
    normalize_user_proxy_group_order_strict(
        &mut root,
        &proxy_group_name_set,
        &generated_proxy_name_set,
        &relay_group_names,
        &proxy_group_order_hints,
    );
    normalize_mihomo_provider_proxy_group_sequence(&mut root, &relay_group_names);
    move_hidden_relay_groups_to_end(&mut root, &relay_group_names);
    expand_mihomo_proxy_group_placeholders(
        &mut root,
        &mihomo_dynamic_region_group_names(&generated_system_provider_name_set, &base_region_map),
        &collect_mihomo_landing_group_names(&generated_system_provider_name_set),
    );
    dedupe_proxy_refs_in_mapping(&mut root);
    ensure_proxy_groups_have_candidates(&mut root, &provider_name_set);
    let system_root = build_mihomo_provider_system_root(generated.clone());
    validate_final_mihomo_config_references(&root, &system_root)?;

    Ok((root, system_root))
}

fn rewrite_mihomo_external_resources(
    root: &mut serde_yaml::Mapping,
    mode: MihomoExternalResourceMode,
    cluster_ca_key_pem: &str,
    resource_mirror_base_url: &str,
) -> Result<(), SubscriptionError> {
    if mode == MihomoExternalResourceMode::Direct {
        return Ok(());
    }

    let mut geox = match root.remove(serde_yaml::Value::String("geox-url".to_string())) {
        None => serde_yaml::Mapping::new(),
        Some(serde_yaml::Value::Mapping(map)) => map,
        Some(_) => {
            return Err(SubscriptionError::MihomoExternalResourceMirrorInvalid {
                kind: "geox-url".to_string(),
                name: "geox-url".to_string(),
                reason: "must be a mapping",
            });
        }
    };

    for (key, value) in geox.iter_mut() {
        let Some(name) = key.as_str() else {
            continue;
        };
        let Some(url) = value.as_str() else {
            return Err(SubscriptionError::MihomoExternalResourceMirrorInvalid {
                kind: "geox-url".to_string(),
                name: name.to_string(),
                reason: "URL must be a string",
            });
        };
        *value = serde_yaml::Value::String(build_mihomo_mirror_url(
            cluster_ca_key_pem,
            resource_mirror_base_url,
            "geox-url",
            name,
            url,
        )?);
    }
    for (name, url) in crate::mihomo_resources::fixed_geox_assets() {
        geox.entry(serde_yaml::Value::String((*name).to_string()))
            .or_insert_with(|| {
                serde_yaml::Value::String(
                    build_mihomo_mirror_url(
                        cluster_ca_key_pem,
                        resource_mirror_base_url,
                        "geox-url",
                        name,
                        url,
                    )
                    .expect("fixed Mihomo GeoX URL must be mirrorable"),
                )
            });
    }
    root.insert(
        serde_yaml::Value::String("geox-url".to_string()),
        serde_yaml::Value::Mapping(geox),
    );

    for provider_kind in ["rule-providers", "proxy-providers"] {
        let Some(serde_yaml::Value::Mapping(providers)) =
            root.get_mut(serde_yaml::Value::String(provider_kind.to_string()))
        else {
            continue;
        };
        for (provider_name, provider) in providers.iter_mut() {
            let Some(name) = provider_name.as_str() else {
                continue;
            };
            if provider_kind == "proxy-providers" && name == MIHOMO_SYSTEM_PROVIDER_NAME {
                continue;
            }
            let serde_yaml::Value::Mapping(provider_map) = provider else {
                continue;
            };
            let Some(url_value) = provider_map.get(serde_yaml::Value::String("url".to_string()))
            else {
                continue;
            };
            let Some(url) = url_value.as_str().map(str::to_string) else {
                return Err(SubscriptionError::MihomoExternalResourceMirrorInvalid {
                    kind: provider_kind.to_string(),
                    name: name.to_string(),
                    reason: "URL must be a string",
                });
            };
            if provider_map.contains_key(serde_yaml::Value::String("header".to_string()))
                || provider_map.contains_key(serde_yaml::Value::String("headers".to_string()))
            {
                return Err(SubscriptionError::MihomoExternalResourceMirrorInvalid {
                    kind: provider_kind.to_string(),
                    name: name.to_string(),
                    reason: "custom headers are not allowed",
                });
            }
            let mirror_url = build_mihomo_mirror_url(
                cluster_ca_key_pem,
                resource_mirror_base_url,
                provider_kind,
                name,
                &url,
            )?;
            provider_map.insert(
                serde_yaml::Value::String("url".to_string()),
                serde_yaml::Value::String(mirror_url),
            );
            provider_map.insert(
                serde_yaml::Value::String("proxy".to_string()),
                serde_yaml::Value::String("DIRECT".to_string()),
            );
        }
    }

    Ok(())
}

fn build_mihomo_mirror_url(
    cluster_ca_key_pem: &str,
    resource_mirror_base_url: &str,
    kind: &str,
    name: &str,
    original_url: &str,
) -> Result<String, SubscriptionError> {
    let normalized = normalize_mihomo_external_url(original_url).ok_or_else(|| {
        SubscriptionError::MihomoExternalResourceMirrorInvalid {
            kind: kind.to_string(),
            name: name.to_string(),
            reason: "only HTTPS URLs without userinfo are allowed",
        }
    })?;
    let resource_id = crate::mihomo_resources::resource_id(cluster_ca_key_pem, &normalized);
    Ok(format!(
        "{}/{}",
        resource_mirror_base_url.trim_end_matches('/'),
        resource_id
    ))
}

pub fn normalize_mihomo_external_url(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if let Some(host) = url.host_str() {
        let lower = host.to_ascii_lowercase();
        if lower != host {
            url.set_host(Some(&lower)).ok()?;
        }
    }
    url.set_fragment(None);
    Some(url)
}

pub fn mihomo_external_resource_urls(
    profile: &UserMihomoProfile,
) -> Result<Vec<Url>, SubscriptionError> {
    let mut urls = Vec::new();
    let root = parse_mixin_mapping(&profile.mixin_yaml)?;
    collect_mihomo_mapping_urls(&root, "geox-url", &mut urls);
    collect_mihomo_provider_urls(&root, "rule-providers", &mut urls);
    collect_mihomo_provider_urls(&root, "proxy-providers", &mut urls);
    let extra_providers = parse_extra_proxy_providers_yaml(&profile.extra_proxy_providers_yaml)?;
    collect_urls_from_provider_map(&extra_providers, &mut urls);
    Ok(urls)
}

fn collect_mihomo_mapping_urls(root: &serde_yaml::Mapping, key: &str, urls: &mut Vec<Url>) {
    let Some(serde_yaml::Value::Mapping(map)) =
        root.get(serde_yaml::Value::String(key.to_string()))
    else {
        return;
    };
    for value in map.values() {
        if let Some(url) = value.as_str().and_then(normalize_mihomo_external_url) {
            urls.push(url);
        }
    }
}

fn collect_mihomo_provider_urls(root: &serde_yaml::Mapping, key: &str, urls: &mut Vec<Url>) {
    let Some(serde_yaml::Value::Mapping(map)) =
        root.get(serde_yaml::Value::String(key.to_string()))
    else {
        return;
    };
    collect_urls_from_provider_map(map, urls);
}

fn collect_urls_from_provider_map(map: &serde_yaml::Mapping, urls: &mut Vec<Url>) {
    for value in map.values() {
        let Some(provider) = value.as_mapping() else {
            continue;
        };
        if let Some(url) = provider
            .get(serde_yaml::Value::String("url".to_string()))
            .and_then(serde_yaml::Value::as_str)
            .and_then(normalize_mihomo_external_url)
        {
            urls.push(url);
        }
    }
}

pub fn build_mihomo_provider_system_yaml(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<String, SubscriptionError> {
    let mut rng = rand::thread_rng();
    let relay_node_ids = build_mihomo_subscribed_node_ids(user, memberships, endpoints, nodes)?;
    let relay_group_by_node_id =
        build_mihomo_relay_group_name_by_node_id(memberships, endpoints, nodes, &relay_node_ids);
    let mut generated_direct_proxies = build_mihomo_generated_proxies(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &relay_group_by_node_id,
        &mut rng,
    )?;
    let root = build_mihomo_provider_system_root(std::mem::take(&mut generated_direct_proxies));

    serde_yaml::to_string(&serde_yaml::Value::Mapping(root)).map_err(|e| {
        SubscriptionError::YamlSerialize {
            reason: e.to_string(),
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn validate_mihomo_profile_via_provider_render(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
    profile: &UserMihomoProfile,
    system_provider_url: &str,
) -> Result<(), SubscriptionError> {
    let _ = build_mihomo_provider_roots_with_node_probes(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        node_egress_probes,
        profile,
        system_provider_url,
        MihomoExternalResourceMode::Direct,
        "",
    )?;
    Ok(())
}

#[allow(dead_code)]
fn remap_provider_only_proxy_refs_to_landing_groups(
    rename_map: &mut std::collections::BTreeMap<String, String>,
    provider_proxy_names: &std::collections::BTreeSet<String>,
) {
    for name in provider_proxy_names {
        let Some((_, base)) = classify_proxy_ref_name(name) else {
            continue;
        };
        rename_map
            .entry(name.clone())
            .or_insert_with(|| format!("🛬 {base}"));
    }
    for target in rename_map.values_mut() {
        let Some((_, base)) = classify_proxy_ref_name(target) else {
            continue;
        };
        if provider_proxy_names.contains(target) {
            *target = format!("🛬 {base}");
        }
    }
}

fn mihomo_relay_group_name(base: &str) -> String {
    format!(
        "{MIHOMO_RELAY_GROUP_PREFIX}{}",
        mihomo_relay_group_base(base)
    )
}

fn mihomo_relay_group_base(base: &str) -> String {
    if is_mihomo_legacy_region_relay_base(base) {
        format!("relay-{base}")
    } else {
        base.to_string()
    }
}

fn is_mihomo_legacy_region_relay_base(base: &str) -> bool {
    MIHOMO_REGION_GROUPS
        .iter()
        .any(|region| region.name == base)
}

const MIHOMO_DEFAULT_HEALTH_CHECK_URL: &str = "https://www.gstatic.com/generate_204";

fn api_base_health_check_url(api_base_url: &str) -> String {
    let base = api_base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return mihomo_default_health_check_url();
    }
    format!("{base}/api/health")
}

fn mihomo_default_health_check_url() -> String {
    MIHOMO_DEFAULT_HEALTH_CHECK_URL.to_string()
}

fn is_public_api_base_url(api_base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(api_base_url.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
        return false;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(ip) => {
                !(ip.is_private()
                    || ip.is_loopback()
                    || ip.is_link_local()
                    || ip.is_broadcast()
                    || ip.is_documentation()
                    || ip.is_unspecified())
            }
            std::net::IpAddr::V6(ip) => {
                !(ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local())
            }
        };
    }
    true
}

fn select_relay_health_api_base_url(
    api_base_urls: &std::collections::BTreeSet<String>,
) -> Option<String> {
    let mut public_urls = api_base_urls
        .iter()
        .map(|url| url.trim())
        .filter(|url| !url.is_empty())
        .filter(|url| is_public_api_base_url(url))
        .map(str::to_string)
        .collect::<Vec<_>>();
    (public_urls.len() == 1).then(|| public_urls.remove(0))
}

fn mihomo_relay_group_base_from_access_host(access_host: &str) -> String {
    let base = slugify_mihomo_relay_access_host(access_host.trim());
    mihomo_relay_group_base(&base)
}

fn slugify_mihomo_relay_access_host(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => out.push(byte as char),
            b'.' => {
                if !out.ends_with('-') {
                    out.push('-');
                }
            }
            b'-' => out.push_str("-dash-"),
            other => out.push_str(&format!("-x{other:02x}-")),
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    if out.is_empty() {
        return "node".to_string();
    }
    out
}

fn build_mihomo_subscribed_node_ids(
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<std::collections::BTreeSet<String>, SubscriptionError> {
    let endpoints_by_id = endpoints
        .iter()
        .map(|e| (e.endpoint_id.as_str(), e))
        .collect::<std::collections::BTreeMap<_, _>>();
    let nodes_by_id = nodes
        .iter()
        .map(|n| (n.node_id.as_str(), n))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut node_ids = std::collections::BTreeSet::<String>::new();

    for membership in memberships {
        if membership.user_id != user.user_id {
            return Err(SubscriptionError::MembershipUserMismatch {
                expected_user_id: user.user_id.clone(),
                got_user_id: membership.user_id.clone(),
            });
        }
        let endpoint = endpoints_by_id
            .get(membership.endpoint_id.as_str())
            .copied()
            .ok_or_else(|| SubscriptionError::MissingEndpoint {
                endpoint_id: membership.endpoint_id.clone(),
            })?;
        let node = nodes_by_id
            .get(endpoint.node_id.as_str())
            .copied()
            .ok_or_else(|| SubscriptionError::MissingNode {
                node_id: endpoint.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            })?;
        if node.access_host.trim().is_empty() {
            return Err(SubscriptionError::EmptyNodeAccessHost {
                node_id: node.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            });
        }
        node_ids.insert(node.node_id.clone());
    }

    Ok(node_ids)
}

fn select_relay_health_url(
    access_host: &str,
    managed_vless_ports: std::collections::BTreeSet<u16>,
    api_base_urls: std::collections::BTreeSet<String>,
) -> String {
    if let Some(port) = managed_vless_ports.iter().next().copied() {
        if port == 443 {
            return format!(
                "https://{}{path}",
                access_host.trim(),
                path = crate::vless_https_canary::GENERATE_204_PATH
            );
        }
        return format!(
            "https://{}:{port}{path}",
            access_host.trim(),
            path = crate::vless_https_canary::GENERATE_204_PATH
        );
    }

    if let Some(api_base_url) = select_relay_health_api_base_url(&api_base_urls) {
        return api_base_health_check_url(&api_base_url);
    }

    tracing::warn!(
        access_host = %access_host,
        api_base_url_count = api_base_urls.len(),
        "mihomo relay group has zero or multiple public api_base_url values for one access_host; using default health check"
    );
    mihomo_default_health_check_url()
}

fn stable_short_hash(input: &str) -> String {
    use sha2::{Digest as _, Sha256};

    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..3])
}

fn build_mihomo_relay_group_name_by_node_id(
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    relay_node_ids: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeMap<String, String> {
    let mut group_by_access_host = std::collections::BTreeMap::<String, String>::new();
    for group in build_mihomo_relay_groups(memberships, endpoints, nodes, relay_node_ids) {
        group_by_access_host.insert(group.access_host, group.name);
    }

    nodes
        .iter()
        .filter(|node| relay_node_ids.contains(&node.node_id))
        .filter_map(|node| {
            group_by_access_host
                .get(node.access_host.trim())
                .cloned()
                .map(|group| (node.node_id.clone(), group))
        })
        .collect()
}

fn build_mihomo_legacy_relay_ref_migration_map(
    _nodes: &[Node],
    _relay_node_ids: &std::collections::BTreeSet<String>,
    _node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
) -> std::collections::BTreeMap<String, String> {
    legacy_relay_ref_direct_fallback_map()
}

fn legacy_relay_ref_direct_fallback_map() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::from([
        (MIHOMO_SHARED_OUTER_GROUP.to_string(), "DIRECT".to_string()),
        (MIHOMO_LEGACY_OUTER_GROUP.to_string(), "DIRECT".to_string()),
    ]);
    for region in MIHOMO_REGION_GROUPS {
        out.insert(
            format!("{MIHOMO_RELAY_GROUP_PREFIX}{}", region.name),
            "DIRECT".to_string(),
        );
    }
    out
}

fn build_mihomo_system_provider_entry(system_provider_url: &str) -> serde_yaml::Mapping {
    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("http".to_string()),
    );
    map.insert(
        serde_yaml::Value::String("url".to_string()),
        serde_yaml::Value::String(system_provider_url.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("path".to_string()),
        serde_yaml::Value::String(MIHOMO_SYSTEM_PROVIDER_PATH.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("interval".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(3600)),
    );
    let mut health_check = serde_yaml::Mapping::new();
    health_check.insert(
        serde_yaml::Value::String("enable".to_string()),
        serde_yaml::Value::Bool(true),
    );
    health_check.insert(
        serde_yaml::Value::String("url".to_string()),
        serde_yaml::Value::String("https://www.gstatic.com/generate_204".to_string()),
    );
    health_check.insert(
        serde_yaml::Value::String("interval".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(300)),
    );
    map.insert(
        serde_yaml::Value::String("health-check".to_string()),
        serde_yaml::Value::Mapping(health_check),
    );
    map
}

pub const MIHOMO_SYSTEM_PROVIDER_NAME: &str = "xp-system-generated";
const MIHOMO_SYSTEM_PROVIDER_PATH: &str = "./providers/xp-system-generated.yaml";
const MIHOMO_RELAY_GROUP_PREFIX: &str = "🛣️ ";
const MIHOMO_SHARED_OUTER_GROUP: &str = "🛣️ JP/HK/SG";
const MIHOMO_LEGACY_OUTER_GROUP: &str = "🛣️ JP/HK/TW";
const MIHOMO_OUTER_FILTER: &str =
    "(?i)(日本|🇯🇵|Japan|JP|香港|🇭🇰|HongKong|Hong Kong|HK|新加坡|🇸🇬|Singapore|SG)";
const MIHOMO_OUTER_URL_TEST_TOLERANCE: i64 = 50;
const MIHOMO_FAIL_CLOSED_FALLBACK: &str = "REJECT";
const MIHOMO_PROXY_GROUP_HELPER_KEY: &str = "proxy-group";
const MIHOMO_PROXY_GROUP_WITH_RELAY_HELPER_KEY: &str = "proxy-group_with_relay";
const MIHOMO_APP_PROXY_GROUP_HELPER_KEY: &str = "app-proxy-group";
const MIHOMO_REGION_GROUP_NAMES: [&str; 14] = [
    "🌟 Japan",
    "🔒 Japan",
    "🌟 HongKong",
    "🔒 HongKong",
    "🌟 Taiwan",
    "🔒 Taiwan",
    "🌟 Korea",
    "🔒 Korea",
    "🌟 Singapore",
    "🔒 Singapore",
    "🌟 US",
    "🔒 US",
    "🌟 Other",
    "🔒 Other",
];
const MIHOMO_LEGACY_REGION_GROUP_NAMES: [&str; 7] = [
    "🤯 Japan",
    "🤯 HongKong",
    "🤯 Taiwan",
    "🤯 Korea",
    "🤯 Singapore",
    "🤯 US",
    "🤯 Other",
];

#[derive(Clone, Copy)]
struct MihomoRegionGroup {
    name: &'static str,
    filter: &'static str,
    subscription_region: NodeSubscriptionRegion,
    slug_hints: &'static [&'static str],
}

const MIHOMO_REGION_GROUPS: [MihomoRegionGroup; 7] = [
    MihomoRegionGroup {
        name: "Japan",
        filter: "日本|🇯🇵|Japan|JP",
        subscription_region: NodeSubscriptionRegion::Japan,
        slug_hints: &["jp", "japan", "tokyo", "osaka"],
    },
    MihomoRegionGroup {
        name: "HongKong",
        filter: "香港|🇭🇰|HongKong|Hong Kong|HK",
        subscription_region: NodeSubscriptionRegion::HongKong,
        slug_hints: &["hk", "hongkong", "hong-kong", "hong kong"],
    },
    MihomoRegionGroup {
        name: "Taiwan",
        filter: "台湾|台灣|🇹🇼|Taiwan|TW",
        subscription_region: NodeSubscriptionRegion::Taiwan,
        slug_hints: &["tw", "taiwan", "taipei"],
    },
    MihomoRegionGroup {
        name: "Korea",
        filter: "韩国|韓國|🇰🇷|Korea|KR",
        subscription_region: NodeSubscriptionRegion::Korea,
        slug_hints: &["kr", "korea", "seoul"],
    },
    MihomoRegionGroup {
        name: "Singapore",
        filter: "新加坡|🇸🇬|Singapore|SG",
        subscription_region: NodeSubscriptionRegion::Singapore,
        slug_hints: &["sg", "singapore"],
    },
    MihomoRegionGroup {
        name: "US",
        filter: "美国|🇺🇸|United States|USA|US",
        subscription_region: NodeSubscriptionRegion::Us,
        slug_hints: &["us", "usa", "united-states", "united states", "america"],
    },
    MihomoRegionGroup {
        name: "Other",
        filter: ".*",
        subscription_region: NodeSubscriptionRegion::Other,
        slug_hints: &[],
    },
];

const MIHOMO_LEGACY_FALLBACK_REGION_GROUPS: [MihomoRegionGroup; 4] = [
    MihomoRegionGroup {
        name: "Japan",
        filter: "日本|🇯🇵|Japan|JP",
        subscription_region: NodeSubscriptionRegion::Japan,
        slug_hints: &["jp", "japan", "tokyo", "osaka"],
    },
    MihomoRegionGroup {
        name: "HongKong",
        filter: "香港|🇭🇰|HongKong|Hong Kong|HK",
        subscription_region: NodeSubscriptionRegion::HongKong,
        slug_hints: &["hk", "hongkong", "hong-kong", "hong kong"],
    },
    MihomoRegionGroup {
        name: "Taiwan",
        filter: "台湾|台灣|🇹🇼|Taiwan|TW",
        subscription_region: NodeSubscriptionRegion::Taiwan,
        slug_hints: &["tw", "taiwan", "taipei"],
    },
    MihomoRegionGroup {
        name: "Korea",
        filter: "韩国|韓國|🇰🇷|Korea|KR",
        subscription_region: NodeSubscriptionRegion::Korea,
        slug_hints: &["kr", "korea", "seoul"],
    },
];

const MIHOMO_LANDING_POOL_GROUP: &str = "🔒 落地";
const MIHOMO_AUTOMATIC_LANDING_POOL_GROUP: &str = "🤯 落地";
const MIHOMO_APP_PROXY_GROUP_MATCHERS: [&str; 4] =
    ["💎 节点选择", "🗽 大流量", "🎯 全球直连", "🛑 全球拦截"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MihomoProxyGroupOrderHints {
    basic: Vec<String>,
    relay: Vec<String>,
    app: Vec<String>,
}

fn collect_mihomo_base_names(
    proxy_names: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::<String>::new();
    for name in proxy_names {
        let Some((_, base)) = classify_proxy_ref_name(name) else {
            continue;
        };
        out.insert(base);
    }
    out
}

#[allow(dead_code)]
fn build_mihomo_base_region_map(
    nodes: &[Node],
    node_egress_probes: &std::collections::BTreeMap<String, NodeEgressProbeState>,
) -> std::collections::BTreeMap<String, NodeSubscriptionRegion> {
    let node_prefix_map = build_node_prefix_map(nodes);
    let mut out = std::collections::BTreeMap::<String, NodeSubscriptionRegion>::new();
    for node in nodes {
        let prefix = node_prefix_map
            .get(&node.node_id)
            .cloned()
            .unwrap_or_else(|| slugify_node_name(&node.node_name));
        let region = node_egress_probes
            .get(&node.node_id)
            .and_then(stored_subscription_region)
            .or_else(|| legacy_subscription_region_from_base(&prefix))
            .unwrap_or(NodeSubscriptionRegion::Other);
        out.insert(prefix, region);
    }
    out
}

#[allow(dead_code)]
fn stored_subscription_region(probe: &NodeEgressProbeState) -> Option<NodeSubscriptionRegion> {
    probe
        .last_success_at
        .as_ref()
        .or(probe.classification_invalidated_at.as_ref())
        .map(|_| probe.subscription_region)
}

#[allow(dead_code)]
fn legacy_subscription_region_from_base(base: &str) -> Option<NodeSubscriptionRegion> {
    subscription_region_from_base_with_groups(base, &MIHOMO_LEGACY_FALLBACK_REGION_GROUPS)
}

fn managed_subscription_region_from_base(base: &str) -> NodeSubscriptionRegion {
    subscription_region_from_base_with_groups(base, &MIHOMO_REGION_GROUPS)
        .unwrap_or(NodeSubscriptionRegion::Other)
}

fn subscription_region_from_base_with_groups(
    base: &str,
    groups: &[MihomoRegionGroup],
) -> Option<NodeSubscriptionRegion> {
    let lower = base.to_ascii_lowercase();
    let normalized = lower.replace('-', " ");
    groups.iter().find_map(|region| {
        region
            .slug_hints
            .iter()
            .any(|hint| lower.contains(hint) || normalized.contains(hint))
            .then_some(region.subscription_region)
    })
}

fn resolved_subscription_region_for_base(
    base: &str,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
) -> NodeSubscriptionRegion {
    base_region_map
        .get(base)
        .copied()
        .unwrap_or_else(|| managed_subscription_region_from_base(base))
}

fn canonical_region_wrapper_name(name: &str) -> Option<&'static str> {
    match name {
        "🌟 Japan" | "🔒 Japan" | "🤯 Japan" => Some("🌟 Japan"),
        "🌟 Korea" | "🔒 Korea" | "🤯 Korea" => Some("🌟 Korea"),
        "🌟 HongKong" | "🔒 HongKong" | "🤯 HongKong" => Some("🌟 HongKong"),
        "🌟 Taiwan" | "🔒 Taiwan" | "🤯 Taiwan" => Some("🌟 Taiwan"),
        "🌟 Singapore" | "🔒 Singapore" | "🤯 Singapore" => Some("🌟 Singapore"),
        "🌟 US" | "🔒 US" | "🤯 US" => Some("🌟 US"),
        "🌟 Other" | "🔒 Other" | "🤯 Other" => Some("🌟 Other"),
        _ => None,
    }
}

struct MihomoRelayInjectionContext<'a> {
    relay_groups: &'a [MihomoRelayGroup],
    relay_group_names: &'a std::collections::BTreeSet<String>,
    preserved_custom_relay_group_names: &'a std::collections::BTreeSet<String>,
}

fn inject_mihomo_proxy_groups(
    root: &mut serde_yaml::Mapping,
    provider_names: &[String],
    generated_proxy_name_set: &std::collections::BTreeSet<String>,
    region_proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
    relay_context: MihomoRelayInjectionContext<'_>,
) {
    let mut groups = match root.remove(serde_yaml::Value::String("proxy-groups".to_string())) {
        Some(serde_yaml::Value::Sequence(seq)) => seq,
        _ => Vec::new(),
    };

    let base_names = collect_mihomo_base_names(generated_proxy_name_set);

    let mut override_names = std::collections::BTreeSet::<String>::new();
    override_names.insert(MIHOMO_LANDING_POOL_GROUP.to_string());
    override_names.insert(MIHOMO_AUTOMATIC_LANDING_POOL_GROUP.to_string());
    override_names.extend(
        MIHOMO_REGION_GROUP_NAMES
            .iter()
            .map(|name| (*name).to_string()),
    );
    override_names.extend(
        MIHOMO_LEGACY_REGION_GROUP_NAMES
            .iter()
            .map(|name| (*name).to_string()),
    );

    groups.retain(|value| {
        let serde_yaml::Value::Mapping(map) = value else {
            return true;
        };
        let Some(name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(|v| v.as_str())
        else {
            return true;
        };
        if relay_context
            .preserved_custom_relay_group_names
            .contains(name)
        {
            return true;
        }
        // `🛬 {base}` landing groups are system-generated and depend on the user's actual proxies.
        // Treat all mixin-provided landing groups as overridable, even when the base doesn't
        // exist anymore (e.g. user access removed, or profile reused across users).
        if name.starts_with("🛬 ") || relay_context.relay_group_names.contains(name) {
            return false;
        }
        if is_mihomo_legacy_outer_group_reference(name)
            || is_mihomo_legacy_system_region_relay_alias_group(name, map)
        {
            return false;
        }
        !override_names.contains(name)
    });

    let provider_values = provider_names
        .iter()
        .map(|name| serde_yaml::Value::String(name.clone()))
        .collect::<Vec<_>>();
    let outer_provider_values = provider_names
        .iter()
        .filter(|name| name.as_str() != MIHOMO_SYSTEM_PROVIDER_NAME)
        .map(|name| serde_yaml::Value::String(name.clone()))
        .collect::<Vec<_>>();

    let direct_access_names = node_selector::provider_direct_access_names(generated_proxy_name_set);
    let landing_groups =
        inject_mihomo_landing_groups(&mut groups, generated_proxy_name_set, &base_names);
    inject_mihomo_default_aggregate_groups(
        &mut groups,
        &provider_values,
        &landing_groups,
        direct_access_names.clone(),
        !direct_access_names.is_empty(),
    );
    inject_mihomo_relay_groups(
        &mut groups,
        &outer_provider_values,
        relay_context.relay_groups,
        None,
    );
    node_selector::inject_mihomo_default(&mut groups, &landing_groups, &direct_access_names);
    inject_mihomo_region_groups(
        &mut groups,
        &provider_values,
        region_proxy_name_set,
        base_region_map,
        &landing_groups,
    );
    inject_mihomo_landing_pool_group(&mut groups, &landing_groups);
    if !direct_access_names.is_empty() {
        groups.push(mihomo_url_test_group(
            MIHOMO_AUTOMATIC_LANDING_POOL_GROUP,
            true,
            direct_access_names.clone(),
        ));
    }

    root.insert(
        serde_yaml::Value::String("proxy-groups".to_string()),
        serde_yaml::Value::Sequence(groups),
    );
}

fn inject_mihomo_provider_proxy_groups(
    root: &mut serde_yaml::Mapping,
    provider_names: &[String],
    generated_proxy_name_set: &std::collections::BTreeSet<String>,
    provider_proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
    relay_context: MihomoRelayInjectionContext<'_>,
) {
    let mut groups = match root.remove(serde_yaml::Value::String("proxy-groups".to_string())) {
        Some(serde_yaml::Value::Sequence(seq)) => seq,
        _ => Vec::new(),
    };

    let base_names = collect_mihomo_base_names(generated_proxy_name_set);

    let mut override_names = std::collections::BTreeSet::<String>::new();
    override_names.insert(MIHOMO_LANDING_POOL_GROUP.to_string());
    override_names.insert(MIHOMO_AUTOMATIC_LANDING_POOL_GROUP.to_string());
    override_names.extend(
        MIHOMO_REGION_GROUP_NAMES
            .iter()
            .map(|name| (*name).to_string()),
    );
    override_names.extend(
        MIHOMO_LEGACY_REGION_GROUP_NAMES
            .iter()
            .map(|name| (*name).to_string()),
    );

    groups.retain(|value| {
        let serde_yaml::Value::Mapping(map) = value else {
            return true;
        };
        let Some(name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(|v| v.as_str())
        else {
            return true;
        };
        if relay_context
            .preserved_custom_relay_group_names
            .contains(name)
        {
            return true;
        }
        if name.starts_with("🛬 ") || relay_context.relay_group_names.contains(name) {
            return false;
        }
        if is_mihomo_legacy_outer_group_reference(name)
            || is_mihomo_legacy_system_region_relay_alias_group(name, map)
        {
            return false;
        }
        !override_names.contains(name)
    });

    let provider_values = provider_names
        .iter()
        .map(|name| serde_yaml::Value::String(name.clone()))
        .collect::<Vec<_>>();
    let system_provider_values = vec![serde_yaml::Value::String(
        MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
    )];
    let outer_provider_values = provider_names
        .iter()
        .filter(|name| name.as_str() != MIHOMO_SYSTEM_PROVIDER_NAME)
        .map(|name| serde_yaml::Value::String(name.clone()))
        .collect::<Vec<_>>();

    let direct_access_names = node_selector::provider_direct_access_names(provider_proxy_name_set);
    let landing_groups = inject_mihomo_provider_landing_groups(
        &mut groups,
        &system_provider_values,
        provider_proxy_name_set,
        &base_names,
    );
    inject_mihomo_default_aggregate_groups(
        &mut groups,
        &provider_values,
        &landing_groups,
        Vec::new(),
        !direct_access_names.is_empty(),
    );
    inject_mihomo_relay_groups(
        &mut groups,
        &outer_provider_values,
        relay_context.relay_groups,
        Some(MIHOMO_SYSTEM_PROVIDER_NAME),
    );
    node_selector::inject_mihomo_provider(
        &mut groups,
        &landing_groups,
        &system_provider_values,
        &direct_access_names,
    );
    inject_mihomo_provider_region_groups(
        &mut groups,
        &provider_values,
        provider_proxy_name_set,
        base_region_map,
        &landing_groups,
    );
    inject_mihomo_landing_pool_group(&mut groups, &landing_groups);
    if !direct_access_names.is_empty() {
        groups.push(mihomo_provider_url_test_group(
            MIHOMO_AUTOMATIC_LANDING_POOL_GROUP,
            true,
            &system_provider_values,
            &direct_access_names,
        ));
    }

    root.insert(
        serde_yaml::Value::String("proxy-groups".to_string()),
        serde_yaml::Value::Sequence(groups),
    );
}

fn collect_mihomo_relay_group_names(
    relay_groups: &[MihomoRelayGroup],
) -> std::collections::BTreeSet<String> {
    relay_groups
        .iter()
        .map(|group| group.name.clone())
        .collect()
}

fn mihomo_proxy_reserved_names(
    generated_proxy_names: &std::collections::BTreeSet<String>,
    relay_group_names: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    generated_proxy_names
        .iter()
        .chain(relay_group_names.iter())
        .cloned()
        .collect()
}

pub fn mihomo_reserved_proxy_names_for_import(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<std::collections::BTreeSet<String>, SubscriptionError> {
    let relay_node_ids = build_mihomo_subscribed_node_ids(user, memberships, endpoints, nodes)?;
    let relay_groups = build_mihomo_relay_groups(memberships, endpoints, nodes, &relay_node_ids);
    let relay_group_names = collect_mihomo_relay_group_names(&relay_groups);
    let relay_group_by_node_id =
        build_mihomo_relay_group_name_by_node_id(memberships, endpoints, nodes, &relay_node_ids);
    let mut rng = rand::thread_rng();
    let generated = build_mihomo_generated_proxies(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &relay_group_by_node_id,
        &mut rng,
    )?;
    let generated_proxy_names = collect_top_level_proxy_names(&generated);
    Ok(mihomo_proxy_reserved_names(
        &generated_proxy_names,
        &relay_group_names,
    ))
}

fn is_mihomo_legacy_region_relay_alias(name: &str) -> bool {
    name.strip_prefix(MIHOMO_RELAY_GROUP_PREFIX)
        .is_some_and(is_mihomo_legacy_region_relay_base)
}

fn is_mihomo_legacy_shared_outer_group_reference(name: &str) -> bool {
    matches!(name, MIHOMO_SHARED_OUTER_GROUP | MIHOMO_LEGACY_OUTER_GROUP)
}

fn is_mihomo_legacy_outer_group_reference(name: &str) -> bool {
    is_mihomo_legacy_shared_outer_group_reference(name) || is_mihomo_legacy_region_relay_alias(name)
}

fn is_mihomo_legacy_system_region_relay_alias_group(name: &str, map: &serde_yaml::Mapping) -> bool {
    let Some(base) = name.strip_prefix(MIHOMO_RELAY_GROUP_PREFIX) else {
        return false;
    };
    if !is_mihomo_legacy_region_relay_base(base) {
        return false;
    }
    if map
        .get(serde_yaml::Value::String("type".to_string()))
        .and_then(serde_yaml::Value::as_str)
        != Some("select")
    {
        return false;
    }
    if map
        .get(serde_yaml::Value::String("hidden".to_string()))
        .and_then(serde_yaml::Value::as_bool)
        != Some(true)
    {
        return false;
    }
    let Some(proxies) = map
        .get(serde_yaml::Value::String("proxies".to_string()))
        .and_then(serde_yaml::Value::as_sequence)
    else {
        return false;
    };
    proxies.len() == 1
        && proxies.first().and_then(serde_yaml::Value::as_str)
            == Some(format!("🔒 {base}").as_str())
}

fn collect_custom_relay_group_names(
    root: &serde_yaml::Mapping,
    extra_proxies: &[serde_yaml::Value],
    generated_relay_group_names: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::<String>::new();
    for (idx, proxy) in extra_proxies.iter().enumerate() {
        let Ok(name) = proxy_name_from_yaml(proxy, idx) else {
            continue;
        };
        if name.starts_with(MIHOMO_RELAY_GROUP_PREFIX)
            && !is_mihomo_legacy_outer_group_reference(&name)
            && !generated_relay_group_names.contains(&name)
        {
            out.insert(name);
        }
    }

    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return out;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };
        let Some(name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(serde_yaml::Value::as_str)
        else {
            continue;
        };
        if name.starts_with(MIHOMO_RELAY_GROUP_PREFIX)
            && !is_mihomo_legacy_outer_group_reference(name)
            && !generated_relay_group_names.contains(name)
        {
            out.insert(name.to_string());
        }
    }

    out
}

fn known_non_other_region_filter() -> String {
    [
        "日本",
        "🇯🇵",
        "Japan",
        r"\bJP\b",
        "香港",
        "🇭🇰",
        "HongKong",
        "Hong Kong",
        r"\bHK\b",
        "台湾",
        "台灣",
        "🇹🇼",
        "Taiwan",
        r"\bTW\b",
        "韩国",
        "韓國",
        "🇰🇷",
        "Korea",
        r"\bKR\b",
        "新加坡",
        "🇸🇬",
        "Singapore",
        r"\bSG\b",
        "美国",
        "🇺🇸",
        "United States",
        "USA",
        r"\bUS\b",
    ]
    .into_iter()
    .map(|fragment| format!("(?:{fragment})"))
    .collect::<Vec<_>>()
    .join("|")
}

fn proxy_ref_names_for_region(
    proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
    region: NodeSubscriptionRegion,
    kinds: &[ProxyRefKind],
) -> Vec<String> {
    proxy_name_set
        .iter()
        .filter_map(|name| {
            let (kind, base) = classify_proxy_ref_name(name)?;
            (kinds.contains(&kind)
                && resolved_subscription_region_for_base(&base, base_region_map) == region)
                .then(|| name.clone())
        })
        .collect()
}

fn inject_mihomo_region_groups(
    groups: &mut Vec<serde_yaml::Value>,
    provider_values: &[serde_yaml::Value],
    proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
    _landing_groups: &[String],
) {
    let known_region_filter = known_non_other_region_filter();
    let other_exclude_filter = merge_mihomo_regex(
        Some(known_region_filter.as_str()),
        &non_other_access_names(proxy_name_set, base_region_map),
    )
    .unwrap_or_else(|| known_region_filter.clone());
    for region in MIHOMO_REGION_GROUPS {
        let source_name = format!("🌟 {}", region.name);
        let visible_name = format!("🔒 {}", region.name);

        let leaf_proxies = proxy_ref_names_for_region(
            proxy_name_set,
            base_region_map,
            region.subscription_region,
            &[ProxyRefKind::Reality, ProxyRefKind::Hy2],
        )
        .into_iter()
        .map(serde_yaml::Value::String)
        .collect::<Vec<_>>();

        let mut visible_map = serde_yaml::Mapping::new();
        visible_map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String(visible_name.clone()),
        );
        visible_map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("select".to_string()),
        );
        visible_map.insert(
            serde_yaml::Value::String("empty-fallback".to_string()),
            serde_yaml::Value::String(MIHOMO_FAIL_CLOSED_FALLBACK.to_string()),
        );
        visible_map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        visible_map.insert(
            serde_yaml::Value::String("filter".to_string()),
            serde_yaml::Value::String(region.filter.to_string()),
        );
        if region.subscription_region == NodeSubscriptionRegion::Other {
            visible_map.insert(
                serde_yaml::Value::String("exclude-filter".to_string()),
                serde_yaml::Value::String(other_exclude_filter.clone()),
            );
        }
        if !leaf_proxies.is_empty() {
            visible_map.insert(
                serde_yaml::Value::String("proxies".to_string()),
                serde_yaml::Value::Sequence(leaf_proxies),
            );
        }
        groups.push(serde_yaml::Value::Mapping(visible_map));

        let mut source_map = serde_yaml::Mapping::new();
        source_map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String(source_name.clone()),
        );
        source_map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("fallback".to_string()),
        );
        source_map.insert(
            serde_yaml::Value::String("hidden".to_string()),
            serde_yaml::Value::Bool(true),
        );
        source_map.insert(
            serde_yaml::Value::String("url".to_string()),
            serde_yaml::Value::String(MIHOMO_DEFAULT_HEALTH_CHECK_URL.to_string()),
        );
        source_map.insert(
            serde_yaml::Value::String("interval".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(300)),
        );
        source_map.insert(
            serde_yaml::Value::String("tolerance".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(0)),
        );
        source_map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        source_map.insert(
            serde_yaml::Value::String("filter".to_string()),
            serde_yaml::Value::String(region.filter.to_string()),
        );
        if region.subscription_region == NodeSubscriptionRegion::Other {
            source_map.insert(
                serde_yaml::Value::String("exclude-filter".to_string()),
                serde_yaml::Value::String(other_exclude_filter.clone()),
            );
        }
        source_map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(visible_name.clone())]),
        );
        groups.push(serde_yaml::Value::Mapping(source_map));
    }
}

fn inject_mihomo_landing_groups(
    groups: &mut Vec<serde_yaml::Value>,
    proxy_name_set: &std::collections::BTreeSet<String>,
    base_names: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::<String>::new();

    for base in base_names {
        let group_name = format!("🛬 {base}");
        let proxy_names = base_landing_proxy_names(base, proxy_name_set);
        if proxy_names.is_empty() {
            continue;
        }

        out.push(group_name.clone());

        let mut map = serde_yaml::Mapping::new();
        map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String(group_name),
        );
        map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("fallback".to_string()),
        );
        map.insert(
            serde_yaml::Value::String("url".to_string()),
            serde_yaml::Value::String("https://www.gstatic.com/generate_204".to_string()),
        );
        map.insert(
            serde_yaml::Value::String("interval".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(30)),
        );
        map.insert(
            serde_yaml::Value::String("timeout".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(1000)),
        );
        map.insert(
            serde_yaml::Value::String("max-failed-times".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(1)),
        );
        map.insert(
            serde_yaml::Value::String("lazy".to_string()),
            serde_yaml::Value::Bool(false),
        );
        map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(
                proxy_names
                    .into_iter()
                    .map(serde_yaml::Value::String)
                    .collect(),
            ),
        );
        groups.push(serde_yaml::Value::Mapping(map));
    }

    out
}

fn exact_proxy_name_filter(name: &str) -> String {
    format!("^{}$", regex::escape(name))
}

fn exact_proxy_names_filter(names: &[String]) -> String {
    match names {
        [] => "(?!)".to_string(),
        [name] => exact_proxy_name_filter(name),
        _ => {
            let alternatives = names
                .iter()
                .map(|name| regex::escape(name))
                .collect::<Vec<_>>()
                .join("|");
            format!("^(?:{alternatives})$")
        }
    }
}

fn base_chain_proxy_names(
    base: &str,
    proxy_name_set: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    [
        format!("{base}-ss-chain"),
        format!("{base}-reality-chain"),
        format!("{base}-hy2-chain"),
    ]
    .into_iter()
    .filter(|name| proxy_name_set.contains(name))
    .collect()
}

fn base_landing_proxy_names(
    base: &str,
    proxy_name_set: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let chain_names = base_chain_proxy_names(base, proxy_name_set);
    let direct_names = [format!("{base}-reality"), format!("{base}-hy2")]
        .into_iter()
        .filter(|name| proxy_name_set.contains(name))
        .collect::<Vec<_>>();
    if direct_names.is_empty() && chain_names.is_empty() {
        return Vec::new();
    }

    // Reality stays the primary landing candidate; Hysteria2 follows because it
    // carries UDP and survives hostile TCP paths.
    let mut names = direct_names;
    names.extend(chain_names);
    names
}

fn inject_mihomo_provider_landing_groups(
    groups: &mut Vec<serde_yaml::Value>,
    provider_values: &[serde_yaml::Value],
    provider_proxy_name_set: &std::collections::BTreeSet<String>,
    base_names: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::<String>::new();

    for base in base_names {
        let group_name = format!("🛬 {base}");
        let proxy_names = base_landing_proxy_names(base, provider_proxy_name_set);
        if proxy_names.is_empty() {
            continue;
        }

        out.push(group_name.clone());

        let mut map = serde_yaml::Mapping::new();
        map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String(group_name),
        );
        map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("fallback".to_string()),
        );
        map.insert(
            serde_yaml::Value::String("url".to_string()),
            serde_yaml::Value::String("https://www.gstatic.com/generate_204".to_string()),
        );
        map.insert(
            serde_yaml::Value::String("interval".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(30)),
        );
        map.insert(
            serde_yaml::Value::String("timeout".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(1000)),
        );
        map.insert(
            serde_yaml::Value::String("max-failed-times".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(1)),
        );
        map.insert(
            serde_yaml::Value::String("lazy".to_string()),
            serde_yaml::Value::Bool(false),
        );
        map.insert(
            serde_yaml::Value::String("empty-fallback".to_string()),
            serde_yaml::Value::String(MIHOMO_FAIL_CLOSED_FALLBACK.to_string()),
        );
        map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        map.insert(
            serde_yaml::Value::String("filter".to_string()),
            serde_yaml::Value::String(exact_proxy_names_filter(&proxy_names)),
        );
        groups.push(serde_yaml::Value::Mapping(map));
    }

    out
}

fn inject_mihomo_provider_region_groups(
    groups: &mut Vec<serde_yaml::Value>,
    provider_values: &[serde_yaml::Value],
    proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
    _landing_groups: &[String],
) {
    let known_region_filter = known_non_other_region_filter();
    // `Other` must not repeat a node that already has a named region. The coarse
    // word-boundary filter misses `us2-*`-style names, so the exact access names
    // of every named region are excluded as well. Other's own nodes stay.
    let named_region_access_names = non_other_access_names(proxy_name_set, base_region_map);
    for region in MIHOMO_REGION_GROUPS {
        let source_name = format!("🌟 {}", region.name);
        let visible_name = format!("🔒 {}", region.name);

        let reality_names = proxy_ref_names_for_region(
            proxy_name_set,
            base_region_map,
            region.subscription_region,
            &[ProxyRefKind::Reality],
        );
        let ss_direct_names = proxy_ref_names_for_region(
            proxy_name_set,
            base_region_map,
            region.subscription_region,
            &[ProxyRefKind::SsDirect],
        );
        let hy2_names = proxy_ref_names_for_region(
            proxy_name_set,
            base_region_map,
            region.subscription_region,
            &[ProxyRefKind::Hy2],
        );
        let mut exact_names = reality_names;
        exact_names.extend(hy2_names);

        let mut visible_map = serde_yaml::Mapping::new();
        visible_map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String(visible_name.clone()),
        );
        visible_map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("select".to_string()),
        );
        visible_map.insert(
            serde_yaml::Value::String("empty-fallback".to_string()),
            serde_yaml::Value::String(MIHOMO_FAIL_CLOSED_FALLBACK.to_string()),
        );
        visible_map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        let region_filter = if region.subscription_region == NodeSubscriptionRegion::Other {
            ".*".to_string()
        } else if exact_names.is_empty() {
            region.filter.to_string()
        } else {
            format!(
                "(?:{})|(?:{})",
                region.filter,
                exact_proxy_names_filter(&exact_names)
            )
        };
        visible_map.insert(
            serde_yaml::Value::String("filter".to_string()),
            serde_yaml::Value::String(region_filter.clone()),
        );
        let exclude_filter = if region.subscription_region == NodeSubscriptionRegion::Other {
            merge_mihomo_regex(Some(known_region_filter.as_str()), &ss_direct_names)
        } else {
            merge_mihomo_regex(None, &ss_direct_names)
        };
        let exclude_filter = if region.subscription_region == NodeSubscriptionRegion::Other {
            merge_mihomo_regex(exclude_filter.as_deref(), &named_region_access_names)
        } else {
            exclude_filter
        };
        if let Some(exclude_filter) = exclude_filter.clone() {
            visible_map.insert(
                serde_yaml::Value::String("exclude-filter".to_string()),
                serde_yaml::Value::String(exclude_filter),
            );
        }
        groups.push(serde_yaml::Value::Mapping(visible_map));

        let mut source_map = serde_yaml::Mapping::new();
        source_map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String(source_name.clone()),
        );
        source_map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("fallback".to_string()),
        );
        source_map.insert(
            serde_yaml::Value::String("hidden".to_string()),
            serde_yaml::Value::Bool(true),
        );
        source_map.insert(
            serde_yaml::Value::String("url".to_string()),
            serde_yaml::Value::String(MIHOMO_DEFAULT_HEALTH_CHECK_URL.to_string()),
        );
        source_map.insert(
            serde_yaml::Value::String("interval".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(300)),
        );
        source_map.insert(
            serde_yaml::Value::String("tolerance".to_string()),
            serde_yaml::Value::Number(serde_yaml::Number::from(0)),
        );
        source_map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        source_map.insert(
            serde_yaml::Value::String("filter".to_string()),
            serde_yaml::Value::String(region_filter),
        );
        if let Some(exclude_filter) = exclude_filter {
            source_map.insert(
                serde_yaml::Value::String("exclude-filter".to_string()),
                serde_yaml::Value::String(exclude_filter),
            );
        }
        source_map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(visible_name.clone())]),
        );
        groups.push(serde_yaml::Value::Mapping(source_map));
    }
}

fn non_other_access_names(
    proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
) -> Vec<String> {
    MIHOMO_REGION_GROUPS
        .iter()
        .filter(|region| region.subscription_region != NodeSubscriptionRegion::Other)
        .flat_map(|region| {
            proxy_ref_names_for_region(
                proxy_name_set,
                base_region_map,
                region.subscription_region,
                &[
                    ProxyRefKind::Reality,
                    ProxyRefKind::Hy2,
                    ProxyRefKind::RealityChain,
                    ProxyRefKind::Hy2Chain,
                    ProxyRefKind::SsChain,
                ],
            )
        })
        .collect()
}

fn provider_ss_direct_names(proxy_name_set: &std::collections::BTreeSet<String>) -> Vec<String> {
    proxy_name_set
        .iter()
        .filter_map(|name| {
            let (kind, _) = classify_proxy_ref_name(name)?;
            matches!(kind, ProxyRefKind::SsDirect).then_some(name.clone())
        })
        .collect()
}

fn merge_mihomo_regex(existing: Option<&str>, exact_names: &[String]) -> Option<String> {
    if exact_names.is_empty() {
        return existing.map(ToString::to_string);
    }

    let exact_filter = exact_proxy_names_filter(exact_names);
    match existing {
        Some(existing) if !existing.is_empty() => {
            Some(format!("(?:{existing})|(?:{exact_filter})"))
        }
        _ => Some(exact_filter),
    }
}

fn inject_mihomo_provider_high_quality_access(
    root: &mut serde_yaml::Mapping,
    provider_proxy_name_set: &std::collections::BTreeSet<String>,
) {
    let access_names = node_selector::provider_direct_access_names(provider_proxy_name_set);
    if access_names.is_empty() {
        return;
    }

    let ss_direct_names = provider_ss_direct_names(provider_proxy_name_set);
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };
        if map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(serde_yaml::Value::as_str)
            != Some("🔒 高质量")
        {
            continue;
        }

        let use_key = serde_yaml::Value::String("use".to_string());
        match map.get_mut(&use_key) {
            Some(serde_yaml::Value::Sequence(use_values)) => {
                if !use_values
                    .iter()
                    .any(|value| value.as_str() == Some(MIHOMO_SYSTEM_PROVIDER_NAME))
                {
                    use_values.insert(
                        0,
                        serde_yaml::Value::String(MIHOMO_SYSTEM_PROVIDER_NAME.to_string()),
                    );
                }
            }
            _ => {
                map.insert(
                    use_key,
                    serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(
                        MIHOMO_SYSTEM_PROVIDER_NAME.to_string(),
                    )]),
                );
            }
        }

        let filter_key = serde_yaml::Value::String("filter".to_string());
        if let Some(filter) = merge_mihomo_regex(
            map.get(&filter_key).and_then(serde_yaml::Value::as_str),
            &access_names,
        ) {
            map.insert(filter_key, serde_yaml::Value::String(filter));
        }

        let exclude_key = serde_yaml::Value::String("exclude-filter".to_string());
        if let Some(exclude_filter) = merge_mihomo_regex(
            map.get(&exclude_key).and_then(serde_yaml::Value::as_str),
            &ss_direct_names,
        ) {
            map.insert(exclude_key, serde_yaml::Value::String(exclude_filter));
        }
    }
}

fn inject_mihomo_landing_pool_group(
    groups: &mut Vec<serde_yaml::Value>,
    landing_groups: &[String],
) {
    let mut proxies = landing_groups
        .iter()
        .map(|name| serde_yaml::Value::String(name.clone()))
        .collect::<Vec<_>>();
    if proxies.is_empty() {
        proxies.push(serde_yaml::Value::String("DIRECT".to_string()));
    }

    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String(MIHOMO_LANDING_POOL_GROUP.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("url-test".to_string()),
    );
    map.insert(
        serde_yaml::Value::String("proxies".to_string()),
        serde_yaml::Value::Sequence(proxies),
    );
    groups.push(serde_yaml::Value::Mapping(map));
}

fn mihomo_proxy_group_name(value: &serde_yaml::Value) -> Option<&str> {
    value
        .as_mapping()?
        .get(serde_yaml::Value::String("name".to_string()))?
        .as_str()
}

fn mihomo_select_group(
    name: &str,
    hidden: bool,
    proxies: impl IntoIterator<Item = String>,
) -> serde_yaml::Value {
    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String(name.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("select".to_string()),
    );
    if hidden {
        map.insert(
            serde_yaml::Value::String("hidden".to_string()),
            serde_yaml::Value::Bool(true),
        );
    }
    let proxy_values = proxies
        .into_iter()
        .map(serde_yaml::Value::String)
        .collect::<Vec<_>>();
    if !proxy_values.is_empty() {
        map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(proxy_values),
        );
    }
    serde_yaml::Value::Mapping(map)
}

fn default_region_wrapper_group_names() -> impl Iterator<Item = String> {
    MIHOMO_REGION_GROUPS
        .iter()
        .map(|region| format!("🌟 {}", region.name))
}

fn default_all_region_group_names() -> impl Iterator<Item = String> {
    MIHOMO_REGION_GROUPS
        .iter()
        .map(|region| format!("🌟 {}", region.name))
}

fn default_all_group_names(landing_groups: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = std::collections::BTreeSet::<String>::new();
    for name in landing_groups
        .iter()
        .cloned()
        .chain(default_all_region_group_names())
    {
        if seen.insert(name.clone()) {
            names.push(name);
        }
    }
    names
}

fn mihomo_dynamic_region_group_names(
    proxy_name_set: &std::collections::BTreeSet<String>,
    base_region_map: &std::collections::BTreeMap<String, NodeSubscriptionRegion>,
) -> Vec<String> {
    MIHOMO_REGION_GROUPS
        .iter()
        .filter(|region| {
            proxy_name_set.iter().any(|name| {
                let Some((kind, base)) = classify_proxy_ref_name(name) else {
                    return false;
                };
                matches!(kind, ProxyRefKind::Reality | ProxyRefKind::Hy2)
                    && resolved_subscription_region_for_base(&base, base_region_map)
                        == region.subscription_region
            })
        })
        .map(|region| format!("🌟 {}", region.name))
        .collect()
}

fn collect_mihomo_landing_group_names(
    proxy_name_set: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    collect_mihomo_base_names(proxy_name_set)
        .into_iter()
        .filter(|base| !base_landing_proxy_names(base, proxy_name_set).is_empty())
        .map(|base| format!("🛬 {base}"))
        .collect()
}

fn expand_mihomo_proxy_group_placeholders(
    root: &mut serde_yaml::Mapping,
    region_groups: &[String],
    landing_groups: &[String],
) {
    const REGION_PLACEHOLDER: &str = "🌟 <region>";
    const LANDING_PLACEHOLDER: &str = "🛬 <node>";

    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };
        let Some(serde_yaml::Value::Sequence(proxies)) =
            map.get_mut(serde_yaml::Value::String("proxies".to_string()))
        else {
            continue;
        };

        let original = std::mem::take(proxies);
        let mut expanded = Vec::with_capacity(original.len());
        let mut seen = std::collections::BTreeSet::<String>::new();
        for value in original {
            let Some(name) = value.as_str() else {
                expanded.push(value);
                continue;
            };
            let mut push_replacement = |replacement: &str| {
                if seen.insert(replacement.to_string()) {
                    expanded.push(serde_yaml::Value::String(replacement.to_string()));
                }
            };
            match name {
                REGION_PLACEHOLDER => {
                    for replacement in region_groups {
                        push_replacement(replacement);
                    }
                }
                LANDING_PLACEHOLDER => {
                    for replacement in landing_groups {
                        push_replacement(replacement);
                    }
                }
                _ => push_replacement(name),
            }
        }
        *proxies = expanded;
    }
}

fn mihomo_fallback_group(
    name: &str,
    hidden: bool,
    proxies: impl IntoIterator<Item = String>,
) -> serde_yaml::Value {
    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String(name.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("fallback".to_string()),
    );
    if hidden {
        map.insert(
            serde_yaml::Value::String("hidden".to_string()),
            serde_yaml::Value::Bool(true),
        );
    }
    map.insert(
        serde_yaml::Value::String("url".to_string()),
        serde_yaml::Value::String(MIHOMO_DEFAULT_HEALTH_CHECK_URL.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("interval".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(300)),
    );
    map.insert(
        serde_yaml::Value::String("tolerance".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(0)),
    );
    let proxy_values = proxies
        .into_iter()
        .map(serde_yaml::Value::String)
        .collect::<Vec<_>>();
    if !proxy_values.is_empty() {
        map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(proxy_values),
        );
    }
    serde_yaml::Value::Mapping(map)
}

fn mihomo_url_test_group(
    name: &str,
    hidden: bool,
    proxies: impl IntoIterator<Item = String>,
) -> serde_yaml::Value {
    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String(name.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("url-test".to_string()),
    );
    if hidden {
        map.insert(
            serde_yaml::Value::String("hidden".to_string()),
            serde_yaml::Value::Bool(true),
        );
    }
    map.insert(
        serde_yaml::Value::String("url".to_string()),
        serde_yaml::Value::String(MIHOMO_DEFAULT_HEALTH_CHECK_URL.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("interval".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(300)),
    );
    map.insert(
        serde_yaml::Value::String("tolerance".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(0)),
    );
    let proxy_values = proxies
        .into_iter()
        .map(serde_yaml::Value::String)
        .collect::<Vec<_>>();
    if !proxy_values.is_empty() {
        map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(proxy_values),
        );
    }
    serde_yaml::Value::Mapping(map)
}

fn mihomo_provider_url_test_group(
    name: &str,
    hidden: bool,
    provider_values: &[serde_yaml::Value],
    access_point_names: &[String],
) -> serde_yaml::Value {
    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String(name.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("url-test".to_string()),
    );
    if hidden {
        map.insert(
            serde_yaml::Value::String("hidden".to_string()),
            serde_yaml::Value::Bool(true),
        );
    }
    map.insert(
        serde_yaml::Value::String("url".to_string()),
        serde_yaml::Value::String(MIHOMO_DEFAULT_HEALTH_CHECK_URL.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("interval".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(300)),
    );
    map.insert(
        serde_yaml::Value::String("tolerance".to_string()),
        serde_yaml::Value::Number(serde_yaml::Number::from(0)),
    );
    map.insert(
        serde_yaml::Value::String("empty-fallback".to_string()),
        serde_yaml::Value::String(MIHOMO_FAIL_CLOSED_FALLBACK.to_string()),
    );
    map.insert(
        serde_yaml::Value::String("use".to_string()),
        serde_yaml::Value::Sequence(provider_values.to_vec()),
    );
    map.insert(
        serde_yaml::Value::String("filter".to_string()),
        serde_yaml::Value::String(exact_proxy_names_filter(access_point_names)),
    );
    serde_yaml::Value::Mapping(map)
}

fn inject_mihomo_default_aggregate_groups(
    groups: &mut Vec<serde_yaml::Value>,
    provider_values: &[serde_yaml::Value],
    landing_groups: &[String],
    high_quality_proxies: Vec<String>,
    has_access_points: bool,
) {
    const SYSTEM_AGGREGATE_GROUPS: [&str; 6] = [
        "🔒 高质量",
        "💎 高质量",
        MIHOMO_AUTOMATIC_LANDING_POOL_GROUP,
        "🤯 All",
        "🚀 节点选择",
        "💎 节点选择",
    ];
    let mut remaining = Vec::with_capacity(groups.len());
    let mut insert_at = None;
    let mut existing_high_quality = None;
    for group in std::mem::take(groups) {
        if let Some(name) = mihomo_proxy_group_name(&group)
            && SYSTEM_AGGREGATE_GROUPS.contains(&name)
        {
            insert_at.get_or_insert(remaining.len());
            if name == "🔒 高质量" && existing_high_quality.is_none() {
                existing_high_quality = Some(group);
            }
            continue;
        }
        remaining.push(group);
    }

    let mut generated = vec![
        mihomo_high_quality_group(
            existing_high_quality,
            provider_values,
            landing_groups,
            high_quality_proxies,
        ),
        mihomo_fallback_group("💎 高质量", true, {
            let mut proxies = vec!["🔒 高质量".to_string()];
            if has_access_points {
                proxies.push(MIHOMO_AUTOMATIC_LANDING_POOL_GROUP.to_string());
            }
            proxies.push("🤯 All".to_string());
            proxies.push("DIRECT".to_string());
            proxies
        }),
    ];
    generated.push(mihomo_url_test_group(
        "🤯 All",
        true,
        default_all_group_names(landing_groups),
    ));
    let insert_at = insert_at.unwrap_or(remaining.len());
    remaining.splice(insert_at..insert_at, generated);
    *groups = remaining;
}

fn mihomo_high_quality_group(
    existing: Option<serde_yaml::Value>,
    provider_values: &[serde_yaml::Value],
    landing_groups: &[String],
    high_quality_proxies: Vec<String>,
) -> serde_yaml::Value {
    let mut system_proxies = default_region_wrapper_group_names().collect::<Vec<_>>();
    system_proxies.extend(landing_groups.iter().cloned());
    system_proxies.extend(high_quality_proxies);

    let Some(serde_yaml::Value::Mapping(mut map)) = existing else {
        let mut map = serde_yaml::Mapping::new();
        map.insert(
            serde_yaml::Value::String("name".to_string()),
            serde_yaml::Value::String("🔒 高质量".to_string()),
        );
        map.insert(
            serde_yaml::Value::String("type".to_string()),
            serde_yaml::Value::String("select".to_string()),
        );
        map.insert(
            serde_yaml::Value::String("use".to_string()),
            serde_yaml::Value::Sequence(provider_values.to_vec()),
        );
        if !system_proxies.is_empty() {
            map.insert(
                serde_yaml::Value::String("proxies".to_string()),
                serde_yaml::Value::Sequence(
                    system_proxies
                        .into_iter()
                        .map(serde_yaml::Value::String)
                        .collect(),
                ),
            );
        }
        return serde_yaml::Value::Mapping(map);
    };

    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String("🔒 高质量".to_string()),
    );
    map.insert(
        serde_yaml::Value::String("type".to_string()),
        serde_yaml::Value::String("select".to_string()),
    );
    map.insert(
        serde_yaml::Value::String("use".to_string()),
        serde_yaml::Value::Sequence(provider_values.to_vec()),
    );
    if !system_proxies.is_empty() {
        map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(
                system_proxies
                    .into_iter()
                    .map(serde_yaml::Value::String)
                    .collect(),
            ),
        );
    }

    serde_yaml::Value::Mapping(map)
}

fn is_mihomo_system_region_cluster_group(
    name: &str,
    relay_group_names: &std::collections::BTreeSet<String>,
) -> bool {
    relay_group_names.contains(name)
        || is_mihomo_legacy_outer_group_reference(name)
        || name == MIHOMO_LANDING_POOL_GROUP
        || name == MIHOMO_AUTOMATIC_LANDING_POOL_GROUP
        || MIHOMO_REGION_GROUP_NAMES.contains(&name)
        || MIHOMO_LEGACY_REGION_GROUP_NAMES.contains(&name)
}

fn is_mihomo_system_proxy_group(
    name: &str,
    relay_group_names: &std::collections::BTreeSet<String>,
) -> bool {
    name.starts_with("🛬 ")
        || name == "🚀 节点选择"
        || name == "💎 节点选择"
        || name == "🤯 All"
        || is_mihomo_system_region_cluster_group(name, relay_group_names)
}

fn canonical_system_visible_region_option(name: &str) -> Option<&'static str> {
    canonical_region_wrapper_name(name)
}

fn is_managed_region_proxy_reference(name: &str) -> bool {
    is_mihomo_legacy_outer_group_reference(name)
        || canonical_system_visible_region_option(name).is_some()
}

fn helper_proxy_order_sequence(root: &serde_yaml::Mapping, key: &str) -> Vec<String> {
    let Some(serde_yaml::Value::Mapping(map)) =
        root.get(serde_yaml::Value::String(key.to_string()))
    else {
        return Vec::new();
    };
    let Some(serde_yaml::Value::Sequence(seq)) =
        map.get(serde_yaml::Value::String("proxies".to_string()))
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::<String>::new();
    for value in seq {
        let Some(name) = value.as_str() else {
            continue;
        };
        if seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
    }
    out
}

fn collect_mihomo_proxy_group_order_hints(
    root: &serde_yaml::Mapping,
) -> MihomoProxyGroupOrderHints {
    MihomoProxyGroupOrderHints {
        basic: helper_proxy_order_sequence(root, MIHOMO_PROXY_GROUP_HELPER_KEY),
        relay: helper_proxy_order_sequence(root, MIHOMO_PROXY_GROUP_WITH_RELAY_HELPER_KEY),
        app: helper_proxy_order_sequence(root, MIHOMO_APP_PROXY_GROUP_HELPER_KEY),
    }
}

fn proxy_group_contains_managed_region(proxy_names: &[String], canonical_name: &str) -> bool {
    proxy_names
        .iter()
        .any(|name| canonical_system_visible_region_option(name) == Some(canonical_name))
}

fn has_relay_proxy_group_shape(
    proxy_names: &[String],
    generated_proxy_names: &std::collections::BTreeSet<String>,
) -> bool {
    proxy_names.iter().any(|name| {
        name == MIHOMO_LANDING_POOL_GROUP
            || name == MIHOMO_AUTOMATIC_LANDING_POOL_GROUP
            || name.starts_with("🛬 ")
            || (generated_proxy_names.contains(name) && classify_proxy_ref_name(name).is_some())
    })
}

fn has_app_proxy_group_shape(proxy_names: &[String]) -> bool {
    proxy_names
        .iter()
        .any(|name| MIHOMO_APP_PROXY_GROUP_MATCHERS.contains(&name.as_str()))
}

fn select_mihomo_proxy_group_order_hint<'a>(
    proxy_names: &[String],
    generated_proxy_names: &std::collections::BTreeSet<String>,
    hints: &'a MihomoProxyGroupOrderHints,
) -> Option<&'a [String]> {
    if has_relay_proxy_group_shape(proxy_names, generated_proxy_names) {
        return (!hints.relay.is_empty()).then_some(hints.relay.as_slice());
    }
    if has_app_proxy_group_shape(proxy_names) {
        return (!hints.app.is_empty()).then_some(hints.app.as_slice());
    }
    if !hints.basic.is_empty() {
        return Some(&hints.basic);
    }
    None
}

fn normalize_proxy_names_in_place(
    proxy_names: &[String],
    proxy_group_names: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(proxy_names.len());
    let mut emitted_regions = std::collections::BTreeSet::<String>::new();

    for proxy_name in proxy_names {
        if is_mihomo_legacy_outer_group_reference(proxy_name) {
            if proxy_group_names.contains(proxy_name) {
                out.push(proxy_name.clone());
            }
            continue;
        }
        if let Some(canonical_name) = canonical_system_visible_region_option(proxy_name) {
            if proxy_group_names.contains(canonical_name)
                && emitted_regions.insert(canonical_name.to_string())
            {
                out.push(canonical_name.to_string());
            }
            continue;
        }
        out.push(proxy_name.clone());
    }

    out
}

fn normalize_proxy_names_in_place_strict(
    proxy_names: &[String],
    proxy_group_names: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(proxy_names.len());
    let mut emitted_regions = std::collections::BTreeSet::<String>::new();

    for proxy_name in proxy_names {
        if let Some(canonical_name) = canonical_system_visible_region_option(proxy_name) {
            if proxy_group_names.contains(canonical_name)
                && emitted_regions.insert(canonical_name.to_string())
            {
                out.push(canonical_name.to_string());
            }
            continue;
        }
        out.push(proxy_name.clone());
    }

    out
}

fn normalize_proxy_names_from_helper(
    proxy_names: &[String],
    helper_order: &[String],
    proxy_group_names: &std::collections::BTreeSet<String>,
) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(proxy_names.len());
    let mut used_literals = std::collections::BTreeSet::<String>::new();
    let mut emitted_regions = std::collections::BTreeSet::<String>::new();
    let mut matched_any = false;

    for helper_name in helper_order {
        if is_mihomo_legacy_outer_group_reference(helper_name) {
            if proxy_group_names.contains(helper_name)
                && proxy_names.iter().any(|name| name == helper_name)
                && used_literals.insert(helper_name.to_string())
            {
                out.push(helper_name.clone());
                matched_any = true;
            }
            continue;
        }

        if let Some(canonical_name) = canonical_system_visible_region_option(helper_name) {
            if proxy_group_names.contains(canonical_name)
                && proxy_group_contains_managed_region(proxy_names, canonical_name)
                && emitted_regions.insert(canonical_name.to_string())
            {
                out.push(canonical_name.to_string());
                matched_any = true;
            }
            continue;
        }

        if proxy_names.iter().any(|name| name == helper_name)
            && used_literals.insert(helper_name.to_string())
        {
            out.push(helper_name.to_string());
            matched_any = true;
        }
    }

    if !matched_any {
        return None;
    }

    for proxy_name in proxy_names {
        if is_managed_region_proxy_reference(proxy_name) {
            continue;
        }
        if used_literals.insert(proxy_name.clone()) {
            out.push(proxy_name.clone());
        }
    }

    Some(out)
}

fn normalize_proxy_names_from_helper_strict(
    proxy_names: &[String],
    helper_order: &[String],
    proxy_group_names: &std::collections::BTreeSet<String>,
) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(proxy_names.len());
    let mut used_literals = std::collections::BTreeSet::<String>::new();
    let mut emitted_regions = std::collections::BTreeSet::<String>::new();
    let mut matched_any = false;

    for helper_name in helper_order {
        if let Some(canonical_name) = canonical_system_visible_region_option(helper_name) {
            if proxy_group_names.contains(canonical_name)
                && proxy_group_contains_managed_region(proxy_names, canonical_name)
                && emitted_regions.insert(canonical_name.to_string())
            {
                out.push(canonical_name.to_string());
                matched_any = true;
            }
            continue;
        }

        if proxy_names.iter().any(|name| name == helper_name)
            && used_literals.insert(helper_name.to_string())
        {
            out.push(helper_name.to_string());
            matched_any = true;
        }
    }

    if !matched_any {
        return None;
    }

    for proxy_name in proxy_names {
        if canonical_system_visible_region_option(proxy_name).is_some() {
            continue;
        }
        if used_literals.insert(proxy_name.clone()) {
            out.push(proxy_name.clone());
        }
    }

    Some(out)
}

fn append_missing_landing_groups(
    proxy_names: &mut Vec<String>,
    original_proxy_names: &[String],
    proxy_group_names: &std::collections::BTreeSet<String>,
) {
    if !original_proxy_names
        .iter()
        .any(|name| name.starts_with("🛬 "))
    {
        return;
    }

    let missing = proxy_group_names
        .iter()
        .filter(|name| name.starts_with("🛬 ") && !proxy_names.contains(*name))
        .cloned()
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return;
    }

    let insert_at = proxy_names
        .iter()
        .rposition(|name| name.starts_with("🛬 "))
        .map(|idx| idx + 1)
        .unwrap_or(proxy_names.len());
    proxy_names.splice(insert_at..insert_at, missing);
}

fn find_mihomo_system_region_anchor(groups: &[serde_yaml::Value]) -> Option<usize> {
    const MIHOMO_REGION_ANCHOR_NAMES: [&str; 2] = ["💎 高质量", "🔒 高质量"];

    groups
        .iter()
        .enumerate()
        .filter_map(|(idx, group)| {
            let serde_yaml::Value::Mapping(map) = group else {
                return None;
            };
            let name = map
                .get(serde_yaml::Value::String("name".to_string()))
                .and_then(|value| value.as_str())?;
            MIHOMO_REGION_ANCHOR_NAMES
                .contains(&name)
                .then_some(idx + 1)
        })
        .next_back()
}

fn mihomo_provider_system_group_rank(
    name: &str,
    relay_group_names: &std::collections::BTreeSet<String>,
) -> Option<(u8, usize)> {
    if name == "🔒 高质量" {
        return Some((0, 0));
    }
    if name == "💎 高质量" {
        return Some((1, 0));
    }

    for (idx, region) in MIHOMO_REGION_GROUPS.iter().enumerate() {
        if name == format!("🔒 {}", region.name) {
            return Some((2, idx));
        }
    }
    for (idx, region) in MIHOMO_REGION_GROUPS.iter().enumerate() {
        if name == format!("🌟 {}", region.name) {
            return Some((3, idx));
        }
    }
    if name == MIHOMO_LANDING_POOL_GROUP {
        return Some((6, 0));
    }
    if name == MIHOMO_AUTOMATIC_LANDING_POOL_GROUP {
        return Some((7, 0));
    }
    if name == "🤯 All" {
        return Some((8, 0));
    }
    if name == "🚀 节点选择" {
        return Some((9, 0));
    }
    if name == "💎 节点选择" {
        return Some((10, 0));
    }
    if relay_group_names.contains(name) {
        return Some((11, 0));
    }
    if name.strip_prefix("🛬 ").is_some() {
        return Some((5, 0));
    }
    None
}

fn normalize_mihomo_proxy_group_sequence(
    root: &mut serde_yaml::Mapping,
    relay_group_names: &std::collections::BTreeSet<String>,
) {
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    let Some(anchor_index) = find_mihomo_system_region_anchor(groups) else {
        return;
    };

    let mut cluster = Vec::<serde_yaml::Value>::new();
    let mut remaining = Vec::<serde_yaml::Value>::with_capacity(groups.len());
    let mut removed_before_anchor = 0usize;

    for (idx, group) in std::mem::take(groups).into_iter().enumerate() {
        let is_cluster = match &group {
            serde_yaml::Value::Mapping(map) => map
                .get(serde_yaml::Value::String("name".to_string()))
                .and_then(|value| value.as_str())
                .map(|name| is_mihomo_system_region_cluster_group(name, relay_group_names))
                .unwrap_or(false),
            _ => false,
        };
        if is_cluster {
            if idx < anchor_index {
                removed_before_anchor += 1;
            }
            cluster.push(group);
        } else {
            remaining.push(group);
        }
    }

    if cluster.is_empty() {
        *groups = remaining;
        return;
    }

    let insert_at = anchor_index
        .saturating_sub(removed_before_anchor)
        .min(remaining.len());
    remaining.splice(insert_at..insert_at, cluster);
    *groups = remaining;
}

fn normalize_mihomo_provider_proxy_group_sequence(
    root: &mut serde_yaml::Mapping,
    relay_group_names: &std::collections::BTreeSet<String>,
) {
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    let mut cluster = Vec::<(u8, usize, String, serde_yaml::Value)>::new();
    let mut remaining = Vec::<serde_yaml::Value>::with_capacity(groups.len());

    for group in std::mem::take(groups) {
        let cluster_rank = match &group {
            serde_yaml::Value::Mapping(map) => map
                .get(serde_yaml::Value::String("name".to_string()))
                .and_then(|value| value.as_str())
                .and_then(|name| {
                    mihomo_provider_system_group_rank(name, relay_group_names)
                        .map(|rank| (rank.0, rank.1, name.to_string()))
                }),
            _ => None,
        };
        if let Some(rank) = cluster_rank {
            cluster.push((rank.0, rank.1, rank.2, group));
        } else {
            remaining.push(group);
        }
    }

    if cluster.is_empty() {
        *groups = remaining;
        return;
    }

    cluster.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let mut reordered = cluster
        .into_iter()
        .map(|(_, _, _, group)| group)
        .collect::<Vec<_>>();
    reordered.extend(remaining);
    *groups = reordered;
}

fn move_hidden_relay_groups_to_end(
    root: &mut serde_yaml::Mapping,
    relay_group_names: &std::collections::BTreeSet<String>,
) {
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    let mut hidden_relays = Vec::<serde_yaml::Value>::new();
    let mut remaining = Vec::<serde_yaml::Value>::with_capacity(groups.len());
    for group in std::mem::take(groups) {
        let is_hidden_relay = match &group {
            serde_yaml::Value::Mapping(map) => {
                let name = map
                    .get(serde_yaml::Value::String("name".to_string()))
                    .and_then(serde_yaml::Value::as_str);
                let hidden = map
                    .get(serde_yaml::Value::String("hidden".to_string()))
                    .and_then(serde_yaml::Value::as_bool)
                    == Some(true);
                hidden && name.is_some_and(|name| relay_group_names.contains(name))
            }
            _ => false,
        };
        if is_hidden_relay {
            hidden_relays.push(group);
        } else {
            remaining.push(group);
        }
    }
    remaining.extend(hidden_relays);
    *groups = remaining;
}

fn normalize_user_proxy_group_order(
    root: &mut serde_yaml::Mapping,
    proxy_group_names: &std::collections::BTreeSet<String>,
    generated_proxy_names: &std::collections::BTreeSet<String>,
    relay_group_names: &std::collections::BTreeSet<String>,
    hints: &MihomoProxyGroupOrderHints,
) {
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };
        let Some(group_name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        if is_mihomo_system_proxy_group(group_name, relay_group_names) {
            continue;
        }
        if map
            .get(serde_yaml::Value::String("type".to_string()))
            .and_then(|value| value.as_str())
            != Some("select")
        {
            continue;
        }

        let Some(serde_yaml::Value::Sequence(proxies)) =
            map.get_mut(serde_yaml::Value::String("proxies".to_string()))
        else {
            continue;
        };
        let Some(proxy_names) = proxies
            .iter()
            .map(|value| value.as_str().map(ToString::to_string))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        if !proxy_names
            .iter()
            .any(|name| is_managed_region_proxy_reference(name))
        {
            continue;
        }

        let normalized_names =
            select_mihomo_proxy_group_order_hint(&proxy_names, generated_proxy_names, hints)
                .and_then(|helper_order| {
                    normalize_proxy_names_from_helper(&proxy_names, helper_order, proxy_group_names)
                })
                .unwrap_or_else(|| normalize_proxy_names_in_place(&proxy_names, proxy_group_names));
        let mut normalized_names = normalized_names;
        append_missing_landing_groups(&mut normalized_names, &proxy_names, proxy_group_names);
        if normalized_names == proxy_names {
            continue;
        }

        *proxies = normalized_names
            .into_iter()
            .map(serde_yaml::Value::String)
            .collect();
    }
}

fn normalize_user_proxy_group_order_strict(
    root: &mut serde_yaml::Mapping,
    proxy_group_names: &std::collections::BTreeSet<String>,
    generated_proxy_names: &std::collections::BTreeSet<String>,
    relay_group_names: &std::collections::BTreeSet<String>,
    hints: &MihomoProxyGroupOrderHints,
) {
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };
        let Some(group_name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        if is_mihomo_system_proxy_group(group_name, relay_group_names) {
            continue;
        }
        if map
            .get(serde_yaml::Value::String("type".to_string()))
            .and_then(|value| value.as_str())
            != Some("select")
        {
            continue;
        }

        let Some(serde_yaml::Value::Sequence(proxies)) =
            map.get_mut(serde_yaml::Value::String("proxies".to_string()))
        else {
            continue;
        };
        let Some(proxy_names) = proxies
            .iter()
            .map(|value| value.as_str().map(ToString::to_string))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        if !proxy_names
            .iter()
            .any(|name| canonical_system_visible_region_option(name).is_some())
        {
            continue;
        }

        let normalized_names =
            select_mihomo_proxy_group_order_hint(&proxy_names, generated_proxy_names, hints)
                .and_then(|helper_order| {
                    normalize_proxy_names_from_helper_strict(
                        &proxy_names,
                        helper_order,
                        proxy_group_names,
                    )
                })
                .unwrap_or_else(|| {
                    normalize_proxy_names_in_place_strict(&proxy_names, proxy_group_names)
                });
        let mut normalized_names = normalized_names;
        append_missing_landing_groups(&mut normalized_names, &proxy_names, proxy_group_names);
        if normalized_names == proxy_names {
            continue;
        }

        *proxies = normalized_names
            .into_iter()
            .map(serde_yaml::Value::String)
            .collect();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ProxyRefKind {
    Reality,
    SsDirect,
    SsChain,
    RealityChain,
    Hy2,
    Hy2Chain,
}

impl ProxyRefKind {
    const ALL: [Self; 6] = [
        Self::Reality,
        Self::SsDirect,
        Self::SsChain,
        Self::RealityChain,
        Self::Hy2,
        Self::Hy2Chain,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Reality => "reality",
            Self::SsDirect => "ss-direct",
            Self::SsChain => "ss-chain",
            Self::RealityChain => "reality-chain",
            Self::Hy2 => "hy2",
            Self::Hy2Chain => "hy2-chain",
        }
    }
}

fn provider_proxy_order_key(name: &str) -> (String, u8, String) {
    let Some((kind, base)) = classify_proxy_ref_name(name) else {
        return (name.to_string(), u8::MAX, name.to_string());
    };
    let rank = match kind {
        ProxyRefKind::Reality => 0,
        ProxyRefKind::SsChain => 1,
        ProxyRefKind::RealityChain => 2,
        ProxyRefKind::SsDirect => 3,
        ProxyRefKind::Hy2 => 4,
        ProxyRefKind::Hy2Chain => 5,
    };
    (base, rank, name.to_string())
}

fn sort_mihomo_system_provider_proxies(proxies: &mut [serde_yaml::Value]) {
    proxies.sort_by(|a, b| {
        let a_name = a
            .get("name")
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or_default();
        let b_name = b
            .get("name")
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or_default();
        provider_proxy_order_key(a_name).cmp(&provider_proxy_order_key(b_name))
    });
}

fn build_mihomo_provider_system_root(
    mut generated_direct_proxies: Vec<serde_yaml::Value>,
) -> serde_yaml::Mapping {
    sort_mihomo_system_provider_proxies(&mut generated_direct_proxies);

    let mut root = serde_yaml::Mapping::new();
    root.insert(
        serde_yaml::Value::String("proxies".to_string()),
        serde_yaml::Value::Sequence(generated_direct_proxies),
    );
    root
}

fn collect_proxy_names(
    proxies: &[serde_yaml::Value],
) -> Result<std::collections::BTreeSet<String>, SubscriptionError> {
    let mut out = std::collections::BTreeSet::<String>::new();
    for (idx, proxy) in proxies.iter().enumerate() {
        out.insert(proxy_name_from_yaml(proxy, idx)?);
    }
    Ok(out)
}

fn classify_proxy_ref_name(name: &str) -> Option<(ProxyRefKind, String)> {
    if let Some(base) = name.strip_suffix("-reality-chain") {
        return Some((ProxyRefKind::RealityChain, base.to_string()));
    }
    if let Some(base) = name.strip_suffix("-hy2-chain") {
        return Some((ProxyRefKind::Hy2Chain, base.to_string()));
    }
    if let Some(base) = name.strip_suffix("-hy2") {
        return Some((ProxyRefKind::Hy2, base.to_string()));
    }
    if let Some(base) = name.strip_suffix("-ss-chain") {
        return Some((ProxyRefKind::SsChain, base.to_string()));
    }
    if let Some(base) = name.strip_suffix("-reality") {
        return Some((ProxyRefKind::Reality, base.to_string()));
    }
    if let Some(base) = name.strip_suffix("-ss") {
        return Some((ProxyRefKind::SsDirect, base.to_string()));
    }
    if let Some(base) = name.strip_suffix("-chain") {
        return Some((ProxyRefKind::SsChain, base.to_string()));
    }
    None
}

fn collect_generated_proxy_names_by_kind(
    generated: &[serde_yaml::Value],
) -> std::collections::BTreeMap<ProxyRefKind, Vec<(String, String)>> {
    let mut out = std::collections::BTreeMap::<ProxyRefKind, Vec<(String, String)>>::new();
    for (idx, proxy) in generated.iter().enumerate() {
        let Ok(name) = proxy_name_from_yaml(proxy, idx) else {
            continue;
        };
        let Some((kind, base)) = classify_proxy_ref_name(&name) else {
            continue;
        };
        out.entry(kind).or_default().push((base, name));
    }
    out
}

fn collect_template_proxy_refs_by_kind(
    root: &serde_yaml::Mapping,
) -> std::collections::BTreeMap<ProxyRefKind, Vec<(String, String)>> {
    let mut out = std::collections::BTreeMap::<ProxyRefKind, Vec<(String, String)>>::new();
    let mut seen_refs = std::collections::BTreeSet::<String>::new();
    if let Some(groups) = root.get(serde_yaml::Value::String("proxy-groups".to_string())) {
        collect_template_proxy_refs_in_value(groups, &mut seen_refs, &mut out);
    }
    collect_template_proxy_refs_in_mapping(root, &mut seen_refs, &mut out);

    out
}

fn collect_template_proxy_refs_in_mapping(
    mapping: &serde_yaml::Mapping,
    seen_refs: &mut std::collections::BTreeSet<String>,
    out: &mut std::collections::BTreeMap<ProxyRefKind, Vec<(String, String)>>,
) {
    for (key, value) in mapping {
        if key.as_str() == Some("proxies") {
            collect_proxy_refs_from_sequence_value(value, seen_refs, out);
        }
        collect_template_proxy_refs_in_value(value, seen_refs, out);
    }
}

fn collect_template_proxy_refs_in_value(
    value: &serde_yaml::Value,
    seen_refs: &mut std::collections::BTreeSet<String>,
    out: &mut std::collections::BTreeMap<ProxyRefKind, Vec<(String, String)>>,
) {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            collect_template_proxy_refs_in_mapping(mapping, seen_refs, out);
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                collect_template_proxy_refs_in_value(item, seen_refs, out);
            }
        }
        _ => {}
    }
}

fn collect_proxy_refs_from_sequence_value(
    value: &serde_yaml::Value,
    seen_refs: &mut std::collections::BTreeSet<String>,
    out: &mut std::collections::BTreeMap<ProxyRefKind, Vec<(String, String)>>,
) {
    let serde_yaml::Value::Sequence(proxy_refs) = value else {
        return;
    };
    for proxy_ref in proxy_refs {
        let Some(proxy_ref) = proxy_ref.as_str() else {
            continue;
        };
        if !seen_refs.insert(proxy_ref.to_string()) {
            continue;
        }
        let Some((kind, base)) = classify_proxy_ref_name(proxy_ref) else {
            continue;
        };
        out.entry(kind)
            .or_default()
            .push((base, proxy_ref.to_string()));
    }
}

fn build_proxy_reference_rename_map(
    root: &serde_yaml::Mapping,
    generated: &[serde_yaml::Value],
    preserved_proxy_ref_names: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeMap<String, String> {
    let generated_by_kind = collect_generated_proxy_names_by_kind(generated);
    let refs_by_kind = collect_template_proxy_refs_by_kind(root);
    let mut rename_map = std::collections::BTreeMap::<String, String>::new();

    for kind in ProxyRefKind::ALL {
        let old_refs = refs_by_kind
            .get(&kind)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, old_name)| !preserved_proxy_ref_names.contains(old_name))
            .collect::<Vec<_>>();
        if old_refs.is_empty() {
            continue;
        }
        let generated_names = generated_by_kind.get(&kind).cloned().unwrap_or_default();
        if generated_names.is_empty() {
            for (_, old_name) in &old_refs {
                tracing::warn!(
                    proxy_name = %old_name,
                    category = kind.label(),
                    "mihomo proxy-group reference has no generated replacement"
                );
            }
            continue;
        }
        if old_refs.len() != generated_names.len() {
            tracing::warn!(
                category = kind.label(),
                old_count = old_refs.len(),
                generated_count = generated_names.len(),
                "mihomo proxy-group reference count differs from generated proxies; using best-effort remap"
            );
        }

        let mut used_generated = vec![false; generated_names.len()];
        let mut unresolved_old = vec![true; old_refs.len()];

        for (old_idx, (old_base, old_name)) in old_refs.iter().enumerate() {
            if let Some((gen_idx, (_, generated_name))) =
                generated_names
                    .iter()
                    .enumerate()
                    .find(|(gen_idx, (generated_base, _))| {
                        !used_generated[*gen_idx] && generated_base == old_base
                    })
            {
                used_generated[gen_idx] = true;
                unresolved_old[old_idx] = false;
                rename_map.insert(old_name.clone(), generated_name.clone());
            }
        }

        let mut remaining_generated = generated_names
            .iter()
            .enumerate()
            .filter(|(idx, _)| !used_generated[*idx])
            .map(|(_, (_, generated_name))| generated_name.clone());
        for (old_idx, (_, old_name)) in old_refs.iter().enumerate() {
            if !unresolved_old[old_idx] {
                continue;
            }
            let Some(generated_name) = remaining_generated.next() else {
                continue;
            };
            unresolved_old[old_idx] = false;
            rename_map.insert(old_name.clone(), generated_name);
        }

        for (old_idx, (_, old_name)) in old_refs.iter().enumerate() {
            if !unresolved_old[old_idx] {
                continue;
            }
            let fallback = generated_names[old_idx % generated_names.len()].1.clone();
            tracing::warn!(
                proxy_name = %old_name,
                mapped_to = %fallback,
                category = kind.label(),
                "mihomo proxy-group reference remap reused generated proxy due count mismatch"
            );
            rename_map.insert(old_name.clone(), fallback);
        }
    }

    rename_map
}

fn build_landing_group_reference_rename_map(
    root: &serde_yaml::Mapping,
    generated: &[serde_yaml::Value],
    proxy_ref_rename_map: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    let old_refs = collect_template_landing_group_refs(root);
    if old_refs.is_empty() {
        return std::collections::BTreeMap::new();
    }
    let generated_names = collect_generated_landing_group_names(generated);
    if generated_names.is_empty() {
        return std::collections::BTreeMap::new();
    }

    let mut base_rename_map = std::collections::BTreeMap::<String, String>::new();
    for (old_name, new_name) in proxy_ref_rename_map {
        let Some((_, old_base)) = classify_proxy_ref_name(old_name) else {
            continue;
        };
        let Some((_, new_base)) = classify_proxy_ref_name(new_name) else {
            continue;
        };
        base_rename_map.entry(old_base).or_insert(new_base);
    }

    if base_rename_map.is_empty() {
        let mut rename_map = std::collections::BTreeMap::<String, String>::new();
        for (old_name, new_name) in old_refs.into_iter().zip(generated_names) {
            if old_name != new_name {
                rename_map.insert(old_name, new_name);
            }
        }
        return rename_map;
    }

    let mut rename_map = std::collections::BTreeMap::<String, String>::new();
    let mut used_generated = vec![false; generated_names.len()];
    let mut unresolved_old = vec![true; old_refs.len()];

    for (old_idx, old_name) in old_refs.iter().enumerate() {
        let Some(old_base) = old_name.strip_prefix("🛬 ") else {
            continue;
        };
        let Some(new_base) = base_rename_map.get(old_base) else {
            continue;
        };
        let Some((generated_idx, generated_name)) =
            generated_names
                .iter()
                .enumerate()
                .find(|(generated_idx, generated_name)| {
                    !used_generated[*generated_idx]
                        && generated_name.strip_prefix("🛬 ") == Some(new_base.as_str())
                })
        else {
            continue;
        };
        used_generated[generated_idx] = true;
        unresolved_old[old_idx] = false;
        if old_name != generated_name {
            rename_map.insert(old_name.clone(), generated_name.clone());
        }
    }

    let mut remaining_generated = generated_names
        .iter()
        .enumerate()
        .filter(|(idx, _)| !used_generated[*idx])
        .map(|(_, name)| name.clone());
    for (old_idx, old_name) in old_refs.iter().enumerate() {
        if !unresolved_old[old_idx] {
            continue;
        }
        let Some(generated_name) = remaining_generated.next() else {
            continue;
        };
        unresolved_old[old_idx] = false;
        if old_name != &generated_name {
            rename_map.insert(old_name.clone(), generated_name);
        }
    }

    rename_map
}

fn remap_proxy_references_in_mapping(
    mapping: &mut serde_yaml::Mapping,
    rename_map: &std::collections::BTreeMap<String, String>,
) {
    if rename_map.is_empty() {
        return;
    }

    for (key, value) in mapping.iter_mut() {
        let is_proxies_key = key.as_str() == Some("proxies");
        if is_proxies_key {
            remap_proxy_reference_sequence(value, rename_map);
        }
        remap_proxy_references_in_value(value, rename_map);
    }
}

fn remap_proxy_references_in_value(
    value: &mut serde_yaml::Value,
    rename_map: &std::collections::BTreeMap<String, String>,
) {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            remap_proxy_references_in_mapping(mapping, rename_map)
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                remap_proxy_references_in_value(item, rename_map);
            }
        }
        _ => {}
    }
}

fn remap_dialer_proxy_references_in_values(
    values: &mut [serde_yaml::Value],
    rename_map: &std::collections::BTreeMap<String, String>,
) {
    if rename_map.is_empty() {
        return;
    }

    for value in values {
        remap_dialer_proxy_references_in_value(value, rename_map);
    }
}

fn remap_dialer_proxy_references_in_value(
    value: &mut serde_yaml::Value,
    rename_map: &std::collections::BTreeMap<String, String>,
) {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            remap_dialer_proxy_references_in_mapping(mapping, rename_map);
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                remap_dialer_proxy_references_in_value(item, rename_map);
            }
        }
        _ => {}
    }
}

fn remap_dialer_proxy_references_in_mapping(
    mapping: &mut serde_yaml::Mapping,
    rename_map: &std::collections::BTreeMap<String, String>,
) {
    let dialer_proxy_key = serde_yaml::Value::String("dialer-proxy".to_string());
    if let Some(name) = mapping
        .get(&dialer_proxy_key)
        .and_then(serde_yaml::Value::as_str)
        .and_then(|name| rename_map.get(name).cloned())
    {
        mapping.insert(dialer_proxy_key, serde_yaml::Value::String(name));
    }

    for (_, value) in mapping.iter_mut() {
        remap_dialer_proxy_references_in_value(value, rename_map);
    }
}

fn remap_proxy_reference_sequence(
    value: &mut serde_yaml::Value,
    rename_map: &std::collections::BTreeMap<String, String>,
) {
    let serde_yaml::Value::Sequence(seq) = value else {
        return;
    };
    for item in seq {
        let serde_yaml::Value::String(name) = item else {
            continue;
        };
        if let Some(mapped) = rename_map.get(name) {
            *name = mapped.clone();
        }
    }
}

fn remap_legacy_mihomo_outer_group_references(
    root: &mut serde_yaml::Mapping,
    rename_map: &std::collections::BTreeMap<String, String>,
    preserved_custom_relay_group_names: &std::collections::BTreeSet<String>,
    generated_relay_group_names: &std::collections::BTreeSet<String>,
) {
    remap_legacy_mihomo_outer_dialer_proxy_in_mapping(
        root,
        rename_map,
        preserved_custom_relay_group_names,
        generated_relay_group_names,
    );
    remap_legacy_mihomo_outer_rule_targets(
        root,
        rename_map,
        preserved_custom_relay_group_names,
        generated_relay_group_names,
    );
}

fn remap_legacy_mihomo_outer_group_references_in_values(
    values: &mut [serde_yaml::Value],
    rename_map: &std::collections::BTreeMap<String, String>,
    preserved_custom_relay_group_names: &std::collections::BTreeSet<String>,
    generated_relay_group_names: &std::collections::BTreeSet<String>,
) {
    for value in values {
        remap_legacy_mihomo_outer_dialer_proxy_in_value(
            value,
            rename_map,
            preserved_custom_relay_group_names,
            generated_relay_group_names,
        );
    }
}

fn remap_legacy_mihomo_outer_dialer_proxy_in_mapping(
    mapping: &mut serde_yaml::Mapping,
    rename_map: &std::collections::BTreeMap<String, String>,
    preserved_custom_relay_group_names: &std::collections::BTreeSet<String>,
    generated_relay_group_names: &std::collections::BTreeSet<String>,
) {
    let dialer_proxy_key = serde_yaml::Value::String("dialer-proxy".to_string());
    let remapped = mapping
        .get(&dialer_proxy_key)
        .and_then(serde_yaml::Value::as_str)
        .filter(|name| !preserved_custom_relay_group_names.contains(*name))
        .filter(|name| !generated_relay_group_names.contains(*name))
        .and_then(|name| rename_map.get(name).cloned());
    if let Some(remapped) = remapped {
        mapping.insert(dialer_proxy_key, serde_yaml::Value::String(remapped));
    }

    for (_, value) in mapping.iter_mut() {
        remap_legacy_mihomo_outer_dialer_proxy_in_value(
            value,
            rename_map,
            preserved_custom_relay_group_names,
            generated_relay_group_names,
        );
    }
}

fn remap_legacy_mihomo_outer_dialer_proxy_in_value(
    value: &mut serde_yaml::Value,
    rename_map: &std::collections::BTreeMap<String, String>,
    preserved_custom_relay_group_names: &std::collections::BTreeSet<String>,
    generated_relay_group_names: &std::collections::BTreeSet<String>,
) {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            remap_legacy_mihomo_outer_dialer_proxy_in_mapping(
                mapping,
                rename_map,
                preserved_custom_relay_group_names,
                generated_relay_group_names,
            );
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                remap_legacy_mihomo_outer_dialer_proxy_in_value(
                    item,
                    rename_map,
                    preserved_custom_relay_group_names,
                    generated_relay_group_names,
                );
            }
        }
        _ => {}
    }
}

fn remap_legacy_mihomo_outer_rule_targets(
    root: &mut serde_yaml::Mapping,
    rename_map: &std::collections::BTreeMap<String, String>,
    preserved_custom_relay_group_names: &std::collections::BTreeSet<String>,
    generated_relay_group_names: &std::collections::BTreeSet<String>,
) {
    let Some(serde_yaml::Value::Sequence(rules)) =
        root.get_mut(serde_yaml::Value::String("rules".to_string()))
    else {
        return;
    };

    for rule in rules {
        let Some(rule_text) = rule.as_str() else {
            continue;
        };
        let remapped = rule_text
            .split(',')
            .map(|part| {
                let trimmed = part.trim();
                if preserved_custom_relay_group_names.contains(trimmed)
                    || generated_relay_group_names.contains(trimmed)
                {
                    trimmed.to_string()
                } else {
                    rename_map
                        .get(trimmed)
                        .cloned()
                        .unwrap_or_else(|| trimmed.to_string())
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        if remapped != rule_text {
            *rule = serde_yaml::Value::String(remapped);
        }
    }
}

fn dedupe_proxy_refs_in_mapping(mapping: &mut serde_yaml::Mapping) {
    for (key, value) in mapping.iter_mut() {
        if key.as_str() == Some("proxies") {
            dedupe_proxy_refs_in_sequence(value);
        }
        dedupe_proxy_refs_in_value(value);
    }
}

fn collect_template_landing_group_refs(mapping: &serde_yaml::Mapping) -> Vec<String> {
    let mut out = Vec::<String>::new();
    collect_template_landing_group_refs_in_mapping(mapping, &mut out);
    out
}

fn collect_template_landing_group_refs_in_mapping(
    mapping: &serde_yaml::Mapping,
    out: &mut Vec<String>,
) {
    for (key, value) in mapping {
        if key.as_str() == Some("proxies") {
            collect_template_landing_group_refs_in_sequence(value, out);
        }
        collect_template_landing_group_refs_in_value(value, out);
    }
}

fn collect_template_landing_group_refs_in_value(value: &serde_yaml::Value, out: &mut Vec<String>) {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            collect_template_landing_group_refs_in_mapping(mapping, out)
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                collect_template_landing_group_refs_in_value(item, out);
            }
        }
        _ => {}
    }
}

fn collect_template_landing_group_refs_in_sequence(
    value: &serde_yaml::Value,
    out: &mut Vec<String>,
) {
    let serde_yaml::Value::Sequence(seq) = value else {
        return;
    };
    for item in seq {
        let serde_yaml::Value::String(name) = item else {
            continue;
        };
        if name.starts_with("🛬 ") && name != "🛬 <node>" && !out.contains(name) {
            out.push(name.clone());
        }
    }
}

fn collect_generated_landing_group_names(generated: &[serde_yaml::Value]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::<String>::new();
    for proxy in generated {
        let Some(name) = proxy
            .as_mapping()
            .and_then(|map| map.get(serde_yaml::Value::String("name".to_string())))
            .and_then(serde_yaml::Value::as_str)
        else {
            continue;
        };
        let Some((_, base)) = classify_proxy_ref_name(name) else {
            continue;
        };
        seen.insert(base.to_string());
    }
    seen.into_iter().map(|base| format!("🛬 {base}")).collect()
}

fn dedupe_proxy_refs_in_value(value: &mut serde_yaml::Value) {
    match value {
        serde_yaml::Value::Mapping(mapping) => dedupe_proxy_refs_in_mapping(mapping),
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                dedupe_proxy_refs_in_value(item);
            }
        }
        _ => {}
    }
}

fn dedupe_proxy_refs_in_sequence(value: &mut serde_yaml::Value) {
    let serde_yaml::Value::Sequence(seq) = value else {
        return;
    };
    let mut seen = std::collections::BTreeSet::<String>::new();
    seq.retain(|item| {
        let Some(name) = item.as_str() else {
            return true;
        };
        if seen.insert(name.to_string()) {
            return true;
        }
        tracing::warn!(
            proxy_name = name,
            "mihomo duplicate proxy reference removed while flattening mixin"
        );
        false
    });
}

fn prune_template_reference_helper_blocks(root: &mut serde_yaml::Mapping) {
    let keys_to_remove = root
        .iter()
        .filter_map(|(key, value)| {
            let key_str = key.as_str()?;
            if matches!(key_str, "proxies" | "proxy-providers" | "proxy-groups") {
                return None;
            }
            let serde_yaml::Value::Mapping(map) = value else {
                return None;
            };
            if map.len() != 1 {
                return None;
            }
            let (inner_key, inner_value) = map.iter().next()?;
            let inner_key_str = inner_key.as_str()?;
            if !matches!(inner_key_str, "proxies" | "use") {
                return None;
            }
            let serde_yaml::Value::Sequence(seq) = inner_value else {
                return None;
            };
            if !seq.iter().all(|item| item.as_str().is_some()) {
                return None;
            }
            Some(serde_yaml::Value::String(key_str.to_string()))
        })
        .collect::<Vec<_>>();

    for key in keys_to_remove {
        if let Some(key_str) = key.as_str() {
            tracing::debug!(
                key = key_str,
                "removed mihomo mixin helper block after flattening references"
            );
        }
        root.remove(&key);
    }
}

fn parse_mixin_mapping(input: &str) -> Result<serde_yaml::Mapping, SubscriptionError> {
    let root: serde_yaml::Value =
        serde_yaml::from_str(input).map_err(|e| SubscriptionError::MihomoMixinParse {
            reason: e.to_string(),
        })?;
    let serde_yaml::Value::Mapping(map) = root else {
        return Err(SubscriptionError::MihomoMixinRootNotMapping);
    };
    Ok(map)
}

fn parse_extra_proxies_yaml(input: &str) -> Result<Vec<serde_yaml::Value>, SubscriptionError> {
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }

    let root: serde_yaml::Value =
        serde_yaml::from_str(input).map_err(|e| SubscriptionError::MihomoExtraProxiesParse {
            reason: e.to_string(),
        })?;
    let serde_yaml::Value::Sequence(list) = root else {
        return Err(SubscriptionError::MihomoExtraProxiesRootNotSequence);
    };
    Ok(list)
}

fn parse_extra_proxy_providers_yaml(input: &str) -> Result<serde_yaml::Mapping, SubscriptionError> {
    if input.trim().is_empty() {
        return Ok(serde_yaml::Mapping::new());
    }

    let root: serde_yaml::Value = serde_yaml::from_str(input).map_err(|e| {
        SubscriptionError::MihomoExtraProxyProvidersParse {
            reason: e.to_string(),
        }
    })?;
    let serde_yaml::Value::Mapping(map) = root else {
        return Err(SubscriptionError::MihomoExtraProxyProvidersRootNotMapping);
    };
    Ok(map)
}

fn take_mihomo_proxies_field(
    root: &mut serde_yaml::Mapping,
) -> Result<Vec<serde_yaml::Value>, SubscriptionError> {
    match root.remove(serde_yaml::Value::String("proxies".to_string())) {
        None => Ok(Vec::new()),
        Some(serde_yaml::Value::Sequence(list)) => Ok(list),
        Some(_) => Err(SubscriptionError::MihomoExtraProxiesRootNotSequence),
    }
}

fn take_mihomo_proxy_providers_field(
    root: &mut serde_yaml::Mapping,
) -> Result<serde_yaml::Mapping, SubscriptionError> {
    match root.remove(serde_yaml::Value::String("proxy-providers".to_string())) {
        None => Ok(serde_yaml::Mapping::new()),
        Some(serde_yaml::Value::Mapping(map)) => Ok(map),
        Some(_) => Err(SubscriptionError::MihomoExtraProxyProvidersRootNotMapping),
    }
}

fn merge_proxy_provider_mappings(
    target: &mut serde_yaml::Mapping,
    incoming: serde_yaml::Mapping,
) -> Result<(), SubscriptionError> {
    for (key, value) in incoming {
        if let Some(name) = key.as_str()
            && target.contains_key(serde_yaml::Value::String(name.to_string()))
        {
            return Err(SubscriptionError::MihomoExtraProxyProviderConflict {
                name: name.to_string(),
            });
        }
        target.insert(key, value);
    }
    Ok(())
}

fn proxy_name_from_yaml(
    value: &serde_yaml::Value,
    index: usize,
) -> Result<String, SubscriptionError> {
    let serde_yaml::Value::Mapping(map) = value else {
        return Err(SubscriptionError::MihomoProxyNameMissing { index });
    };
    let Some(name_value) = map.get(serde_yaml::Value::String("name".to_string())) else {
        return Err(SubscriptionError::MihomoProxyNameMissing { index });
    };
    let Some(name) = name_value.as_str() else {
        return Err(SubscriptionError::MihomoProxyNameNotString { index });
    };
    Ok(name.to_string())
}

fn set_proxy_name(value: &mut serde_yaml::Value, name: &str) {
    let serde_yaml::Value::Mapping(map) = value else {
        return;
    };
    map.insert(
        serde_yaml::Value::String("name".to_string()),
        serde_yaml::Value::String(name.to_string()),
    );
}

fn merge_and_rename_proxies(
    generated: Vec<serde_yaml::Value>,
    extra: Vec<serde_yaml::Value>,
    reserved_names: &std::collections::BTreeSet<String>,
) -> Result<
    (
        Vec<serde_yaml::Value>,
        std::collections::BTreeMap<String, String>,
    ),
    SubscriptionError,
> {
    let mut out = Vec::with_capacity(generated.len() + extra.len());
    let mut used_names = reserved_names.clone();
    let rename_map = std::collections::BTreeMap::<String, String>::new();

    for (idx, mut proxy) in generated.into_iter().chain(extra).enumerate() {
        let original = proxy_name_from_yaml(&proxy, idx)?;
        let final_name = if used_names.contains(&original) {
            return Err(SubscriptionError::MihomoReservedProxyNameConflict { name: original });
        } else {
            original
        };
        set_proxy_name(&mut proxy, &final_name);
        used_names.insert(final_name);
        out.push(proxy);
    }

    Ok((out, rename_map))
}

fn rename_extra_proxies_with_reserved_names(
    extra: Vec<serde_yaml::Value>,
    reserved_names: &std::collections::BTreeSet<String>,
) -> Result<
    (
        Vec<serde_yaml::Value>,
        std::collections::BTreeMap<String, String>,
    ),
    SubscriptionError,
> {
    let mut out = Vec::with_capacity(extra.len());
    let mut used_names = reserved_names.clone();
    let rename_map = std::collections::BTreeMap::<String, String>::new();

    for (idx, mut proxy) in extra.into_iter().enumerate() {
        let original = proxy_name_from_yaml(&proxy, idx)?;
        let final_name = if used_names.contains(&original) {
            return Err(SubscriptionError::MihomoReservedProxyNameConflict { name: original });
        } else {
            original
        };
        set_proxy_name(&mut proxy, &final_name);
        used_names.insert(final_name);
        out.push(proxy);
    }

    Ok((out, rename_map))
}

fn merge_extra_proxy_reference_rename_map(
    rename_map: &mut std::collections::BTreeMap<String, String>,
    extra_proxy_rename_map: std::collections::BTreeMap<String, String>,
) {
    for (original, renamed) in extra_proxy_rename_map {
        if rename_map.contains_key(&original) {
            tracing::warn!(
                proxy_name = %original,
                renamed_name = %renamed,
                "skipped extra proxy reference remap because a generated proxy remap already exists"
            );
            continue;
        }
        rename_map.insert(original, renamed);
    }
}

fn collect_proxy_group_names(root: &serde_yaml::Mapping) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::<String>::new();
    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return out;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };
        let Some(name) = map
            .get(serde_yaml::Value::String("name".to_string()))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        out.insert(name.to_string());
    }

    out
}

fn is_builtin_outbound_target(name: &str) -> bool {
    matches!(
        name,
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
    )
}

fn validate_use_references_in_value(
    value: &serde_yaml::Value,
    allowed: &std::collections::BTreeSet<String>,
    site: &str,
) -> Result<(), SubscriptionError> {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, child) in map {
                if key.as_str() == Some("use")
                    && let Some(seq) = child.as_sequence()
                {
                    for (idx, item) in seq.iter().enumerate() {
                        let Some(name) = item.as_str() else {
                            continue;
                        };
                        if !allowed.contains(name) {
                            return Err(SubscriptionError::MihomoInvalidFinalConfigReference {
                                site: format!("{site}.use[{idx}]"),
                                target: name.to_string(),
                                kind: "provider",
                            });
                        }
                    }
                }
                validate_use_references_in_value(child, allowed, site)?;
            }
            Ok(())
        }
        serde_yaml::Value::Sequence(seq) => {
            for (idx, child) in seq.iter().enumerate() {
                validate_use_references_in_value(child, allowed, &format!("{site}[{idx}]"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_proxy_references_in_value(
    value: &serde_yaml::Value,
    allowed_proxy_names: &std::collections::BTreeSet<String>,
    allowed_group_names: &std::collections::BTreeSet<String>,
    site: &str,
) -> Result<(), SubscriptionError> {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, child) in map {
                let Some(key_name) = key.as_str() else {
                    validate_proxy_references_in_value(
                        child,
                        allowed_proxy_names,
                        allowed_group_names,
                        site,
                    )?;
                    continue;
                };
                if key_name == "proxies"
                    && let Some(seq) = child.as_sequence()
                {
                    for (idx, item) in seq.iter().enumerate() {
                        let Some(name) = item.as_str() else {
                            continue;
                        };
                        if is_builtin_outbound_target(name)
                            || allowed_proxy_names.contains(name)
                            || allowed_group_names.contains(name)
                        {
                            continue;
                        }
                        return Err(SubscriptionError::MihomoInvalidFinalConfigReference {
                            site: format!("{site}.proxies[{idx}]"),
                            target: name.to_string(),
                            kind: "proxy/group",
                        });
                    }
                }
                if key_name == "dialer-proxy"
                    && let Some(name) = child.as_str()
                    && !is_builtin_outbound_target(name)
                    && !allowed_proxy_names.contains(name)
                    && !allowed_group_names.contains(name)
                {
                    return Err(SubscriptionError::MihomoInvalidFinalConfigReference {
                        site: format!("{site}.dialer-proxy"),
                        target: name.to_string(),
                        kind: "proxy/group",
                    });
                }
                validate_proxy_references_in_value(
                    child,
                    allowed_proxy_names,
                    allowed_group_names,
                    site,
                )?;
            }
            Ok(())
        }
        serde_yaml::Value::Sequence(seq) => {
            for (idx, child) in seq.iter().enumerate() {
                validate_proxy_references_in_value(
                    child,
                    allowed_proxy_names,
                    allowed_group_names,
                    &format!("{site}[{idx}]"),
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_rule_targets(
    root: &serde_yaml::Mapping,
    allowed_proxy_names: &std::collections::BTreeSet<String>,
    allowed_group_names: &std::collections::BTreeSet<String>,
) -> Result<(), SubscriptionError> {
    let Some(serde_yaml::Value::Sequence(rules)) =
        root.get(serde_yaml::Value::String("rules".to_string()))
    else {
        return Ok(());
    };

    for (idx, rule) in rules.iter().enumerate() {
        let Some(rule_text) = rule.as_str() else {
            continue;
        };
        let parts = rule_text.split(',').map(str::trim).collect::<Vec<_>>();
        if parts.len() < 2 {
            continue;
        }
        let target = parts[parts.len() - 1];
        if is_builtin_outbound_target(target)
            || allowed_proxy_names.contains(target)
            || allowed_group_names.contains(target)
        {
            continue;
        }
        return Err(SubscriptionError::MihomoInvalidFinalConfigReference {
            site: format!("rules[{idx}]"),
            target: target.to_string(),
            kind: "rule target",
        });
    }
    Ok(())
}

fn validate_final_mihomo_config_references(
    root: &serde_yaml::Mapping,
    system_payload: &serde_yaml::Mapping,
) -> Result<(), SubscriptionError> {
    let provider_names = root
        .get(serde_yaml::Value::String("proxy-providers".to_string()))
        .and_then(serde_yaml::Value::as_mapping)
        .map(|map| {
            map.keys()
                .filter_map(serde_yaml::Value::as_str)
                .map(str::to_string)
                .collect::<std::collections::BTreeSet<_>>()
        })
        .unwrap_or_default();

    let top_level_proxy_names = root
        .get(serde_yaml::Value::String("proxies".to_string()))
        .and_then(serde_yaml::Value::as_sequence)
        .map(|seq| collect_top_level_proxy_names(seq))
        .unwrap_or_default();
    let mut system_proxy_names = std::collections::BTreeSet::new();
    if let Some(system_seq) = system_payload
        .get(serde_yaml::Value::String("proxies".to_string()))
        .and_then(serde_yaml::Value::as_sequence)
    {
        system_proxy_names.extend(collect_top_level_proxy_names(system_seq));
    }

    let group_names = collect_proxy_group_names(root);
    validate_use_references_in_value(
        &serde_yaml::Value::Mapping(root.clone()),
        &provider_names,
        "proxy-groups",
    )?;
    validate_proxy_references_in_value(
        &serde_yaml::Value::Mapping(root.clone()),
        &top_level_proxy_names,
        &group_names,
        "proxy-groups",
    )?;
    validate_proxy_references_in_value(
        &serde_yaml::Value::Mapping(system_payload.clone()),
        &system_proxy_names,
        &group_names,
        "proxies",
    )?;
    validate_rule_targets(root, &top_level_proxy_names, &group_names)?;
    Ok(())
}

fn collect_top_level_proxy_names(
    proxies: &[serde_yaml::Value],
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::<String>::new();
    for (idx, proxy) in proxies.iter().enumerate() {
        let Ok(name) = proxy_name_from_yaml(proxy, idx) else {
            continue;
        };
        out.insert(name);
    }
    out
}

fn prune_unknown_proxy_provider_names_in_use_fields(
    root: &mut serde_yaml::Mapping,
    allowed: &std::collections::BTreeSet<String>,
) {
    prune_unknown_proxy_provider_names_in_mapping(root, allowed);
}

fn prune_unknown_proxy_provider_names_in_mapping(
    mapping: &mut serde_yaml::Mapping,
    allowed: &std::collections::BTreeSet<String>,
) {
    for (key, value) in mapping.iter_mut() {
        if key.as_str() == Some("use") {
            prune_use_sequence(value, allowed);
        }
        prune_unknown_proxy_provider_names_in_value(value, allowed);
    }
}

fn prune_unknown_proxy_provider_names_in_value(
    value: &mut serde_yaml::Value,
    allowed: &std::collections::BTreeSet<String>,
) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            prune_unknown_proxy_provider_names_in_mapping(map, allowed)
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                prune_unknown_proxy_provider_names_in_value(item, allowed);
            }
        }
        _ => {}
    }
}

fn prune_use_sequence(value: &mut serde_yaml::Value, allowed: &std::collections::BTreeSet<String>) {
    let serde_yaml::Value::Sequence(seq) = value else {
        return;
    };

    let mut seen = std::collections::BTreeSet::<String>::new();
    seq.retain(|item| {
        let Some(name) = item.as_str() else {
            return true;
        };
        if !allowed.contains(name) {
            tracing::warn!(
                provider_name = name,
                "mihomo proxy-provider reference removed (provider not defined)"
            );
            return false;
        }
        if seen.insert(name.to_string()) {
            return true;
        }
        false
    });
}

fn prune_unknown_proxy_names_in_proxies_fields(
    root: &mut serde_yaml::Mapping,
    proxy_names: &std::collections::BTreeSet<String>,
    proxy_group_names: &std::collections::BTreeSet<String>,
) {
    prune_unknown_proxy_names_in_mapping(root, proxy_names, proxy_group_names);
}

fn prune_unknown_proxy_names_in_mapping(
    mapping: &mut serde_yaml::Mapping,
    proxy_names: &std::collections::BTreeSet<String>,
    proxy_group_names: &std::collections::BTreeSet<String>,
) {
    for (key, value) in mapping.iter_mut() {
        if key.as_str() == Some("proxies") {
            prune_proxies_sequence(value, proxy_names, proxy_group_names);
        }
        prune_unknown_proxy_names_in_value(value, proxy_names, proxy_group_names);
    }
}

fn prune_unknown_proxy_names_in_value(
    value: &mut serde_yaml::Value,
    proxy_names: &std::collections::BTreeSet<String>,
    proxy_group_names: &std::collections::BTreeSet<String>,
) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            prune_unknown_proxy_names_in_mapping(map, proxy_names, proxy_group_names)
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                prune_unknown_proxy_names_in_value(item, proxy_names, proxy_group_names);
            }
        }
        _ => {}
    }
}

fn prune_proxies_sequence(
    value: &mut serde_yaml::Value,
    proxy_names: &std::collections::BTreeSet<String>,
    proxy_group_names: &std::collections::BTreeSet<String>,
) {
    let serde_yaml::Value::Sequence(seq) = value else {
        return;
    };

    seq.retain(|item| {
        let Some(name) = item.as_str() else {
            // Keep non-string items untouched.
            return true;
        };
        if matches!(
            name,
            "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
        ) {
            return true;
        }
        if proxy_names.contains(name) || proxy_group_names.contains(name) {
            return true;
        }
        tracing::warn!(
            proxy_name = name,
            "mihomo proxy reference removed (proxy/group not defined)"
        );
        false
    });
}

#[derive(Debug, Clone)]
struct TopLevelProxyMetadata {
    name: String,
    proxy_type: Option<String>,
}

fn collect_top_level_proxy_metadata(root: &serde_yaml::Mapping) -> Vec<TopLevelProxyMetadata> {
    root.get(serde_yaml::Value::String("proxies".to_string()))
        .and_then(|value| value.as_sequence())
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let map = value.as_mapping()?;
            let name = map
                .get(serde_yaml::Value::String("name".to_string()))
                .and_then(|value| value.as_str())?;
            let proxy_type = map
                .get(serde_yaml::Value::String("type".to_string()))
                .and_then(|value| value.as_str())
                .map(str::to_string);
            Some(TopLevelProxyMetadata {
                name: name.to_string(),
                proxy_type,
            })
        })
        .collect()
}

fn compile_proxy_group_regex(
    map: &serde_yaml::Mapping,
    key: &str,
) -> Result<Option<Regex>, regex::Error> {
    let pattern = map
        .get(serde_yaml::Value::String(key.to_string()))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    pattern.map(Regex::new).transpose()
}

fn collect_proxy_group_excluded_types(
    map: &serde_yaml::Mapping,
) -> std::collections::BTreeSet<String> {
    map.get(serde_yaml::Value::String("exclude-type".to_string()))
        .and_then(|value| value.as_str())
        .into_iter()
        .flat_map(|value| value.split('|'))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase())
        .collect()
}

fn group_has_include_all_proxy_candidates(
    map: &serde_yaml::Mapping,
    proxies: &[TopLevelProxyMetadata],
) -> Result<bool, regex::Error> {
    let filter = compile_proxy_group_regex(map, "filter")?;
    let exclude_filter = compile_proxy_group_regex(map, "exclude-filter")?;
    let excluded_types = collect_proxy_group_excluded_types(map);

    Ok(proxies.iter().any(|proxy| {
        if let Some(filter) = &filter
            && !filter.is_match(&proxy.name)
        {
            return false;
        }
        if let Some(exclude_filter) = &exclude_filter
            && exclude_filter.is_match(&proxy.name)
        {
            return false;
        }
        if !excluded_types.is_empty()
            && proxy
                .proxy_type
                .as_ref()
                .is_some_and(|value| excluded_types.contains(&value.to_ascii_lowercase()))
        {
            return false;
        }
        true
    }))
}

fn ensure_proxy_groups_have_candidates(
    root: &mut serde_yaml::Mapping,
    provider_names: &std::collections::BTreeSet<String>,
) {
    // `include-all-proxies` pulls from top-level `proxies`, which we inject before calling this.
    // Treat it as "has candidates" only when we actually have proxies; otherwise keep the DIRECT
    // fallback so the config remains loadable for users with zero memberships.
    let top_level_proxies = collect_top_level_proxy_metadata(root);
    let has_any_proxies = !top_level_proxies.is_empty();

    let Some(serde_yaml::Value::Sequence(groups)) =
        root.get_mut(serde_yaml::Value::String("proxy-groups".to_string()))
    else {
        return;
    };

    for group in groups {
        let serde_yaml::Value::Mapping(map) = group else {
            continue;
        };

        let include_all_providers = map
            .get(serde_yaml::Value::String(
                "include-all-providers".to_string(),
            ))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let include_all_proxies = map
            .get(serde_yaml::Value::String("include-all-proxies".to_string()))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let proxies_len = map
            .get(serde_yaml::Value::String("proxies".to_string()))
            .and_then(|v| v.as_sequence())
            .map(|seq| seq.len())
            .unwrap_or(0);
        let use_len = map
            .get(serde_yaml::Value::String("use".to_string()))
            .and_then(|v| v.as_sequence())
            .map(|seq| seq.len())
            .unwrap_or(0);
        let include_all_proxy_candidates = if include_all_proxies {
            match group_has_include_all_proxy_candidates(map, &top_level_proxies) {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(
                        group_name = map
                            .get(serde_yaml::Value::String("name".to_string()))
                            .and_then(|value| value.as_str())
                            .unwrap_or("<unnamed>"),
                        %error,
                        "failed to evaluate include-all-proxies candidate set; falling back to raw proxy presence"
                    );
                    has_any_proxies
                }
            }
        } else {
            false
        };

        let has_candidates =
            proxies_len > 0 || use_len > 0 || (include_all_providers && !provider_names.is_empty());
        let has_candidates = has_candidates || include_all_proxy_candidates;
        if has_candidates {
            continue;
        }

        // Avoid producing invalid configs when the template references only missing
        // proxies/providers (e.g. extra_* cleared). "DIRECT" keeps the group usable and lets
        // Mihomo accept the config.
        map.insert(
            serde_yaml::Value::String("proxies".to_string()),
            serde_yaml::Value::Sequence(vec![serde_yaml::Value::String("DIRECT".to_string())]),
        );
    }
}

fn slugify_node_name(input: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
            continue;
        }
        if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    if out.is_empty() {
        return "node".to_string();
    }
    out
}

fn build_node_prefix_map(nodes: &[Node]) -> std::collections::BTreeMap<String, String> {
    let mut ordered = nodes
        .iter()
        .map(|node| (node.node_id.clone(), slugify_node_name(&node.node_name)))
        .collect::<Vec<_>>();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    let mut out = std::collections::BTreeMap::<String, String>::new();
    for (node_id, base) in ordered {
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            out.insert(node_id, base);
        } else {
            out.insert(node_id, format!("{base}-{}", count));
        }
    }
    out
}

fn hysteria2_meta(endpoint: &Endpoint) -> Result<Hysteria2EndpointMeta, SubscriptionError> {
    serde_json::from_value(endpoint.meta.clone()).map_err(|e| {
        SubscriptionError::InvalidEndpointMetaHysteria2 {
            endpoint_id: endpoint.endpoint_id.clone(),
            reason: e.to_string(),
        }
    })
}

pub(crate) fn hysteria2_pin(
    meta: &Hysteria2EndpointMeta,
    endpoint: &Endpoint,
) -> Result<Option<String>, SubscriptionError> {
    if meta.tls_mode == Hysteria2TlsMode::SelfSigned && meta.cert_pin_sha256.is_none() {
        return Err(SubscriptionError::Hysteria2MissingPin {
            endpoint_id: endpoint.endpoint_id.clone(),
        });
    }
    Ok(meta.cert_pin_sha256.clone())
}

fn hysteria2_clash_proxy(
    meta: &Hysteria2EndpointMeta,
    endpoint: &Endpoint,
    node: &Node,
    user: &User,
    password: &str,
    name: String,
    dialer_proxy: Option<String>,
) -> Result<ClashProxy, SubscriptionError> {
    let pin = hysteria2_pin(meta, endpoint)?;
    let ports = meta
        .ports
        .map(|range| format!("{}-{}", range.start, range.end));
    let hop_interval = meta.ports.map(|_| meta.hop_interval_secs);
    let (up, down) = match &meta.bandwidth {
        Some(bandwidth) => (
            Some(format!("{} Mbps", bandwidth.down_mbps)),
            Some(format!("{} Mbps", bandwidth.up_mbps)),
        ),
        None => (None, None),
    };
    Ok(ClashProxy::Hysteria2(ClashHysteria2Proxy {
        name,
        proxy_type: "hysteria2".to_string(),
        server: meta
            .advertise_host
            .clone()
            .unwrap_or_else(|| node.access_host.clone()),
        port: endpoint.port,
        ports,
        hop_interval,
        password: format!("{}:{password}", user.user_id),
        obfs: meta
            .obfs_password
            .as_ref()
            .map(|_| "salamander".to_string()),
        obfs_password: meta.obfs_password.clone(),
        sni: node.access_host.clone(),
        skip_cert_verify: false,
        fingerprint: pin,
        up,
        down,
        dialer_proxy,
    }))
}

fn hysteria2_raw_uri(
    meta: &Hysteria2EndpointMeta,
    endpoint: &Endpoint,
    node: &Node,
    user: &User,
    password: &str,
    name_encoded: &str,
) -> Result<String, SubscriptionError> {
    let pin = hysteria2_pin(meta, endpoint)?;
    let auth = percent_encode_rfc3986(&format!("{}:{password}", user.user_id));
    let server = meta.advertise_host.as_deref().unwrap_or(&node.access_host);
    let authority = if server.contains(':') && !server.starts_with('[') {
        format!("[{server}]")
    } else {
        server.to_string()
    };
    let port = match meta.ports {
        Some(range) => format!("{}-{}", range.start, range.end),
        None => endpoint.port.to_string(),
    };
    let mut query = format!("sni={}", percent_encode_rfc3986(&node.access_host));
    if meta.ports.is_some() {
        query.push_str("&hopInterval=");
        query.push_str(&meta.hop_interval_secs.to_string());
        query.push('s');
    }
    if let Some(bandwidth) = &meta.bandwidth {
        query.push_str("&up=");
        query.push_str(&percent_encode_rfc3986(&format!(
            "{} Mbps",
            bandwidth.down_mbps
        )));
        query.push_str("&down=");
        query.push_str(&percent_encode_rfc3986(&format!(
            "{} Mbps",
            bandwidth.up_mbps
        )));
    }
    if let Some(obfs_password) = &meta.obfs_password {
        query.push_str("&obfs=salamander&obfs-password=");
        query.push_str(&percent_encode_rfc3986(obfs_password));
    }
    if let Some(pin) = pin {
        query.push_str("&pinSHA256=");
        query.push_str(&percent_encode_rfc3986(&pin));
    }
    Ok(format!(
        "hysteria2://{auth}@{authority}:{port}?{query}#{name_encoded}"
    ))
}

fn build_mihomo_generated_proxies<R: RngCore + ?Sized>(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    relay_group_by_node_id: &std::collections::BTreeMap<String, String>,
    rng: &mut R,
) -> Result<Vec<serde_yaml::Value>, SubscriptionError> {
    let endpoints_by_id: std::collections::HashMap<&str, &Endpoint> = endpoints
        .iter()
        .map(|e| (e.endpoint_id.as_str(), e))
        .collect();
    let nodes_by_id: std::collections::HashMap<&str, &Node> =
        nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
    let node_prefix_map = build_node_prefix_map(nodes);

    let vless_uuid =
        credentials::derive_vless_uuid(cluster_ca_key_pem, &user.user_id, user.credential_epoch)
            .map_err(|e| SubscriptionError::CredentialDerive {
                reason: e.to_string(),
            })?;
    let ss2022_user_psk_b64 = credentials::derive_ss2022_user_psk_b64(
        cluster_ca_key_pem,
        &user.user_id,
        user.credential_epoch,
    )
    .map_err(|e| SubscriptionError::CredentialDerive {
        reason: e.to_string(),
    })?;
    let hysteria2_password = credentials::derive_hysteria2_password(
        cluster_ca_key_pem,
        &user.user_id,
        user.credential_epoch,
    )
    .map_err(|e| SubscriptionError::CredentialDerive {
        reason: e.to_string(),
    })?;

    let mut ordered_memberships = memberships.to_vec();
    ordered_memberships.sort_by(|a, b| {
        a.endpoint_id
            .cmp(&b.endpoint_id)
            .then_with(|| a.node_id.cmp(&b.node_id))
    });

    let mut out = Vec::<serde_yaml::Value>::new();

    for membership in ordered_memberships {
        if membership.user_id != user.user_id {
            return Err(SubscriptionError::MembershipUserMismatch {
                expected_user_id: user.user_id.clone(),
                got_user_id: membership.user_id,
            });
        }

        let endpoint = endpoints_by_id
            .get(membership.endpoint_id.as_str())
            .copied()
            .ok_or_else(|| SubscriptionError::MissingEndpoint {
                endpoint_id: membership.endpoint_id.clone(),
            })?;
        let node = nodes_by_id
            .get(endpoint.node_id.as_str())
            .copied()
            .ok_or_else(|| SubscriptionError::MissingNode {
                node_id: endpoint.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            })?;
        if node.access_host.trim().is_empty() {
            return Err(SubscriptionError::EmptyNodeAccessHost {
                node_id: node.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            });
        }

        let prefix = node_prefix_map
            .get(&node.node_id)
            .cloned()
            .unwrap_or_else(|| slugify_node_name(&node.node_name));
        let relay_group_name = relay_group_by_node_id
            .get(&node.node_id)
            .cloned()
            .unwrap_or_else(|| mihomo_relay_group_name(&prefix));

        match endpoint.kind {
            EndpointKind::VlessRealityVisionTcp => {
                let meta: crate::protocol::VlessRealityVisionTcpEndpointMeta =
                    serde_json::from_value(endpoint.meta.clone()).map_err(|e| {
                        SubscriptionError::InvalidEndpointMetaVless {
                            endpoint_id: endpoint.endpoint_id.clone(),
                            reason: e.to_string(),
                        }
                    })?;
                let sni = pick_server_name(&meta.reality.server_names, rng).ok_or_else(|| {
                    SubscriptionError::VlessRealityServerNamesEmpty {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    }
                })?;
                let sid = meta.active_short_id.as_str();
                if sid.is_empty() {
                    return Err(SubscriptionError::VlessRealityMissingActiveShortId {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    });
                }
                let transport =
                    mihomo_vless_transport_config(meta.transport, meta.mihomo_xmux.as_ref());
                let proxy = ClashProxy::Vless(ClashVlessProxy {
                    name: format!("{prefix}-reality"),
                    proxy_type: "vless".to_string(),
                    server: node.access_host.clone(),
                    port: endpoint.port,
                    uuid: vless_uuid.clone(),
                    network: transport.network.to_string(),
                    udp: true,
                    tls: true,
                    flow: transport.flow.to_string(),
                    alpn: transport.alpn,
                    servername: sni.to_string(),
                    client_fingerprint: meta.reality.fingerprint,
                    reality_opts: ClashRealityOpts {
                        public_key: meta.reality_keys.public_key,
                        short_id: sid.to_string(),
                    },
                    xhttp_opts: transport.xhttp_opts,
                    dialer_proxy: None,
                });
                out.push(serde_yaml::to_value(proxy).map_err(|e| {
                    SubscriptionError::YamlSerialize {
                        reason: e.to_string(),
                    }
                })?);
                let meta: crate::protocol::VlessRealityVisionTcpEndpointMeta =
                    serde_json::from_value(endpoint.meta.clone()).map_err(|e| {
                        SubscriptionError::InvalidEndpointMetaVless {
                            endpoint_id: endpoint.endpoint_id.clone(),
                            reason: e.to_string(),
                        }
                    })?;
                let sni = pick_server_name(&meta.reality.server_names, rng).ok_or_else(|| {
                    SubscriptionError::VlessRealityServerNamesEmpty {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    }
                })?;
                let sid = meta.active_short_id.as_str();
                if sid.is_empty() {
                    return Err(SubscriptionError::VlessRealityMissingActiveShortId {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    });
                }
                let transport =
                    mihomo_vless_transport_config(meta.transport, meta.mihomo_xmux.as_ref());
                let chain = ClashProxy::Vless(ClashVlessProxy {
                    name: format!("{prefix}-reality-chain"),
                    proxy_type: "vless".to_string(),
                    server: node.access_host.clone(),
                    port: endpoint.port,
                    uuid: vless_uuid.clone(),
                    network: transport.network.to_string(),
                    udp: true,
                    tls: true,
                    flow: transport.flow.to_string(),
                    alpn: transport.alpn,
                    servername: sni.to_string(),
                    client_fingerprint: meta.reality.fingerprint,
                    reality_opts: ClashRealityOpts {
                        public_key: meta.reality_keys.public_key,
                        short_id: sid.to_string(),
                    },
                    xhttp_opts: transport.xhttp_opts,
                    dialer_proxy: Some(relay_group_name.clone()),
                });
                out.push(serde_yaml::to_value(chain).map_err(|e| {
                    SubscriptionError::YamlSerialize {
                        reason: e.to_string(),
                    }
                })?);
            }
            EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
                let meta: Ss2022EndpointMeta = serde_json::from_value(endpoint.meta.clone())
                    .map_err(|e| SubscriptionError::Ss2022UnsupportedMethod {
                        endpoint_id: endpoint.endpoint_id.clone(),
                        got_method: format!("invalid endpoint meta: {e}"),
                    })?;
                if meta.method != SS2022_METHOD_2022_BLAKE3_AES_128_GCM {
                    return Err(SubscriptionError::Ss2022UnsupportedMethod {
                        endpoint_id: endpoint.endpoint_id.clone(),
                        got_method: meta.method,
                    });
                }
                let password = ss2022_password(&meta.server_psk_b64, &ss2022_user_psk_b64);
                let direct = ClashProxy::Ss(ClashSsProxy {
                    name: format!("{prefix}-ss"),
                    proxy_type: "ss".to_string(),
                    server: node.access_host.clone(),
                    port: endpoint.port,
                    cipher: SS2022_METHOD_2022_BLAKE3_AES_128_GCM.to_string(),
                    password: password.clone(),
                    udp: true,
                    dialer_proxy: None,
                    network: None,
                    smux: mihomo_smux_config(&meta.mihomo_smux),
                });
                out.push(serde_yaml::to_value(direct).map_err(|e| {
                    SubscriptionError::YamlSerialize {
                        reason: e.to_string(),
                    }
                })?);

                let chain = ClashProxy::Ss(ClashSsProxy {
                    name: format!("{prefix}-ss-chain"),
                    proxy_type: "ss".to_string(),
                    server: node.access_host.clone(),
                    port: endpoint.port,
                    cipher: SS2022_METHOD_2022_BLAKE3_AES_128_GCM.to_string(),
                    password: password.clone(),
                    udp: true,
                    dialer_proxy: Some(relay_group_name.clone()),
                    network: Some("tcp".to_string()),
                    smux: mihomo_smux_config(&meta.mihomo_smux),
                });
                out.push(serde_yaml::to_value(chain).map_err(|e| {
                    SubscriptionError::YamlSerialize {
                        reason: e.to_string(),
                    }
                })?);
            }
            EndpointKind::Hysteria2 => {
                let meta = hysteria2_meta(endpoint)?;
                let direct = hysteria2_clash_proxy(
                    &meta,
                    endpoint,
                    node,
                    user,
                    &hysteria2_password,
                    format!("{prefix}-hy2"),
                    None,
                )?;
                out.push(serde_yaml::to_value(direct).map_err(|e| {
                    SubscriptionError::YamlSerialize {
                        reason: e.to_string(),
                    }
                })?);
                let chain = hysteria2_clash_proxy(
                    &meta,
                    endpoint,
                    node,
                    user,
                    &hysteria2_password,
                    format!("{prefix}-hy2-chain"),
                    Some(relay_group_name.clone()),
                )?;
                out.push(serde_yaml::to_value(chain).map_err(|e| {
                    SubscriptionError::YamlSerialize {
                        reason: e.to_string(),
                    }
                })?);
            }
        }
    }

    Ok(out)
}

fn build_items(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
) -> Result<Vec<SubscriptionItem>, SubscriptionError> {
    let mut rng = rand::thread_rng();
    build_items_with_rng(
        cluster_ca_key_pem,
        user,
        memberships,
        endpoints,
        nodes,
        &mut rng,
    )
}

fn build_items_with_rng<R: RngCore + ?Sized>(
    cluster_ca_key_pem: &str,
    user: &User,
    memberships: &[NodeUserEndpointMembership],
    endpoints: &[Endpoint],
    nodes: &[Node],
    rng: &mut R,
) -> Result<Vec<SubscriptionItem>, SubscriptionError> {
    let endpoints_by_id: std::collections::HashMap<&str, &Endpoint> = endpoints
        .iter()
        .map(|e| (e.endpoint_id.as_str(), e))
        .collect();
    let nodes_by_id: std::collections::HashMap<&str, &Node> =
        nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();

    let vless_uuid =
        credentials::derive_vless_uuid(cluster_ca_key_pem, &user.user_id, user.credential_epoch)
            .map_err(|e| SubscriptionError::CredentialDerive {
                reason: e.to_string(),
            })?;
    let ss2022_user_psk_b64 = credentials::derive_ss2022_user_psk_b64(
        cluster_ca_key_pem,
        &user.user_id,
        user.credential_epoch,
    )
    .map_err(|e| SubscriptionError::CredentialDerive {
        reason: e.to_string(),
    })?;
    let hysteria2_password = credentials::derive_hysteria2_password(
        cluster_ca_key_pem,
        &user.user_id,
        user.credential_epoch,
    )
    .map_err(|e| SubscriptionError::CredentialDerive {
        reason: e.to_string(),
    })?;

    let mut items = Vec::new();

    for membership in memberships {
        if membership.user_id != user.user_id {
            return Err(SubscriptionError::MembershipUserMismatch {
                expected_user_id: user.user_id.clone(),
                got_user_id: membership.user_id.clone(),
            });
        }

        let endpoint = endpoints_by_id
            .get(membership.endpoint_id.as_str())
            .copied()
            .ok_or_else(|| SubscriptionError::MissingEndpoint {
                endpoint_id: membership.endpoint_id.clone(),
            })?;

        let node = nodes_by_id
            .get(endpoint.node_id.as_str())
            .copied()
            .ok_or_else(|| SubscriptionError::MissingNode {
                node_id: endpoint.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            })?;

        if node.access_host.trim().is_empty() {
            return Err(SubscriptionError::EmptyNodeAccessHost {
                node_id: node.node_id.clone(),
                endpoint_id: endpoint.endpoint_id.clone(),
            });
        }

        let name = build_default_name(user, node, endpoint);
        let name_encoded = percent_encode_rfc3986(&name);

        let host = node.access_host.as_str();
        let port = endpoint.port;

        let (raw_uri, clash_proxy) = match &endpoint.kind {
            EndpointKind::VlessRealityVisionTcp => {
                let meta: crate::protocol::VlessRealityVisionTcpEndpointMeta =
                    serde_json::from_value(endpoint.meta.clone()).map_err(|e| {
                        SubscriptionError::InvalidEndpointMetaVless {
                            endpoint_id: endpoint.endpoint_id.clone(),
                            reason: e.to_string(),
                        }
                    })?;

                let sni = pick_server_name(&meta.reality.server_names, rng).ok_or_else(|| {
                    SubscriptionError::VlessRealityServerNamesEmpty {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    }
                })?;

                let fp = meta.reality.fingerprint.as_str();
                let pbk = meta.reality_keys.public_key.as_str();
                let sid = meta.active_short_id.as_str();
                if sid.is_empty() {
                    return Err(SubscriptionError::VlessRealityMissingActiveShortId {
                        endpoint_id: endpoint.endpoint_id.clone(),
                    });
                }

                let sni_q = percent_encode_rfc3986(sni);
                let fp_q = percent_encode_rfc3986(fp);
                let pbk_q = percent_encode_rfc3986(pbk);
                let sid_q = percent_encode_rfc3986(sid);

                let uri = match meta.transport {
                    VlessRealityTransport::VisionTcp => format!(
                        concat!(
                            "vless://{}@{}:{}?encryption=none&security=reality&type=tcp",
                            "&sni={}&fp={}&pbk={}&sid={}&flow=xtls-rprx-vision#{}"
                        ),
                        vless_uuid, host, port, sni_q, fp_q, pbk_q, sid_q, name_encoded
                    ),
                    VlessRealityTransport::Xhttp => {
                        let path_q = percent_encode_rfc3986(VLESS_XHTTP_PATH);
                        let extra_q = percent_encode_rfc3986(&mihomo_xhttp_share_extra_json(
                            meta.mihomo_xmux.as_ref(),
                        ));
                        format!(
                            concat!(
                                "vless://{}@{}:{}?encryption=none&security=reality&type=xhttp",
                                "&sni={}&fp={}&pbk={}&sid={}&alpn=h2&path={}",
                                "&mode=stream-one&extra={}#{}"
                            ),
                            vless_uuid,
                            host,
                            port,
                            sni_q,
                            fp_q,
                            pbk_q,
                            sid_q,
                            path_q,
                            extra_q,
                            name_encoded
                        )
                    }
                };

                let transport =
                    mihomo_vless_transport_config(meta.transport, meta.mihomo_xmux.as_ref());
                let proxy = ClashProxy::Vless(ClashVlessProxy {
                    name: name.clone(),
                    proxy_type: "vless".to_string(),
                    server: host.to_string(),
                    port,
                    uuid: vless_uuid.clone(),
                    network: transport.network.to_string(),
                    udp: true,
                    tls: true,
                    flow: transport.flow.to_string(),
                    alpn: transport.alpn,
                    servername: sni.to_string(),
                    client_fingerprint: fp.to_string(),
                    reality_opts: ClashRealityOpts {
                        public_key: pbk.to_string(),
                        short_id: sid.to_string(),
                    },
                    xhttp_opts: transport.xhttp_opts,
                    dialer_proxy: None,
                });

                (uri, proxy)
            }
            EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
                let meta: Ss2022EndpointMeta = serde_json::from_value(endpoint.meta.clone())
                    .map_err(|e| SubscriptionError::Ss2022UnsupportedMethod {
                        endpoint_id: endpoint.endpoint_id.clone(),
                        got_method: format!("invalid endpoint meta: {e}"),
                    })?;
                if meta.method != SS2022_METHOD_2022_BLAKE3_AES_128_GCM {
                    return Err(SubscriptionError::Ss2022UnsupportedMethod {
                        endpoint_id: endpoint.endpoint_id.clone(),
                        got_method: meta.method,
                    });
                }

                let password = ss2022_password(&meta.server_psk_b64, &ss2022_user_psk_b64);
                let password_encoded = percent_encode_rfc3986(&password);
                let uri = format!(
                    "ss://{}:{}@{}:{}#{}",
                    SS2022_METHOD_2022_BLAKE3_AES_128_GCM,
                    password_encoded,
                    host,
                    port,
                    name_encoded
                );

                let proxy = ClashProxy::Ss(ClashSsProxy {
                    name: name.clone(),
                    proxy_type: "ss".to_string(),
                    server: host.to_string(),
                    port,
                    cipher: SS2022_METHOD_2022_BLAKE3_AES_128_GCM.to_string(),
                    password,
                    udp: true,
                    dialer_proxy: None,
                    network: None,
                    smux: mihomo_smux_config(&meta.mihomo_smux),
                });

                (uri, proxy)
            }
            EndpointKind::Hysteria2 => {
                let meta = hysteria2_meta(endpoint)?;
                let uri = hysteria2_raw_uri(
                    &meta,
                    endpoint,
                    node,
                    user,
                    &hysteria2_password,
                    &name_encoded,
                )?;
                let proxy = hysteria2_clash_proxy(
                    &meta,
                    endpoint,
                    node,
                    user,
                    &hysteria2_password,
                    name.clone(),
                    None,
                )?;
                (uri, proxy)
            }
        };

        items.push(SubscriptionItem {
            sort_key: SubscriptionSortKey {
                name: name.clone(),
                kind: endpoint_kind_key(&endpoint.kind),
                endpoint_id: endpoint.endpoint_id.clone(),
            },
            raw_uri,
            clash_proxy,
        });
    }

    items.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    Ok(items)
}

pub(crate) fn build_default_name(user: &User, node: &Node, endpoint: &Endpoint) -> String {
    format!("{}-{}-{}", user.display_name, node.node_name, endpoint.tag)
}

fn join_lines_with_trailing_newline(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out.push('\n');
    out
}

fn percent_encode_rfc3986(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        let c = *b;
        let is_unreserved =
            matches!(c, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~');
        if is_unreserved {
            out.push(c as char);
        } else {
            out.push('%');
            out.push(hex_upper_nibble((c >> 4) & 0x0f));
            out.push(hex_upper_nibble(c & 0x0f));
        }
    }
    out
}

fn hex_upper_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => unreachable!("nibble must be <= 15"),
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct ClashConfig {
    proxies: Vec<ClashProxy>,
}

#[cfg(test)]
mod mihomo_fail_closed_tests;
#[cfg(test)]
mod mihomo_interpolation_tests;
#[cfg(test)]
mod mihomo_relay_tests;
mod node_selector;
#[cfg(test)]
mod reality_tests;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod tests;
