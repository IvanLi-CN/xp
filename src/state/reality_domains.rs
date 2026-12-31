//! Global REALITY domain derivation and VLESS metadata update helpers.

use std::collections::{BTreeMap, BTreeSet};

use super::{DesiredStateApplyResult, DesiredStateCommand, PersistedState, StoreError};
use crate::{
    domain::{DomainError, Endpoint, EndpointKind, RealityDomain},
    protocol::{
        RealityServerNamesSource, VlessRealityVisionTcpEndpointMeta, validate_reality_server_name,
    },
};

pub(super) fn apply_command(
    state: &mut PersistedState,
    command: &DesiredStateCommand,
) -> Option<Result<DesiredStateApplyResult, StoreError>> {
    match command {
        DesiredStateCommand::CreateRealityDomain { domain } => Some((|| {
            let mut domain = domain.clone();
            domain.server_name = domain.server_name.trim().to_string();
            if let Err(reason) = validate_reality_server_name(domain.server_name.as_str()) {
                return Err(DomainError::InvalidRealityServerName {
                    server_name: domain.server_name,
                    reason: reason.to_string(),
                }
                .into());
            }
            let key = domain.server_name.to_ascii_lowercase();
            if state
                .reality_domains
                .iter()
                .any(|d| d.server_name.to_ascii_lowercase() == key)
            {
                return Err(DomainError::RealityDomainNameConflict {
                    server_name: domain.server_name,
                }
                .into());
            }
            for node_id in domain.disabled_node_ids.iter() {
                if !state.nodes.contains_key(node_id) {
                    return Err(DomainError::MissingNode {
                        node_id: node_id.clone(),
                    }
                    .into());
                }
            }
            let mut next_domains = state.reality_domains.clone();
            next_domains.push(domain);
            let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;
            state.reality_domains = next_domains;
            apply_vless_meta_updates(&mut state.endpoints, updates)?;
            Ok(DesiredStateApplyResult::Applied)
        })()),
        DesiredStateCommand::PatchRealityDomain {
            domain_id,
            server_name,
            disabled_node_ids,
        } => Some((|| {
            let Some(existing_idx) = state
                .reality_domains
                .iter()
                .position(|d| d.domain_id == *domain_id)
            else {
                return Err(DomainError::RealityDomainNotFound {
                    domain_id: domain_id.clone(),
                }
                .into());
            };
            let mut next_domains = state.reality_domains.clone();
            let mut next = next_domains
                .get(existing_idx)
                .cloned()
                .expect("index checked above");
            if let Some(server_name) = server_name.as_ref() {
                let trimmed = server_name.trim();
                if let Err(reason) = validate_reality_server_name(trimmed) {
                    return Err(DomainError::InvalidRealityServerName {
                        server_name: trimmed.to_string(),
                        reason: reason.to_string(),
                    }
                    .into());
                }
                let key = trimmed.to_ascii_lowercase();
                if next_domains.iter().any(|d| {
                    d.domain_id != next.domain_id && d.server_name.to_ascii_lowercase() == key
                }) {
                    return Err(DomainError::RealityDomainNameConflict {
                        server_name: trimmed.to_string(),
                    }
                    .into());
                }
                next.server_name = trimmed.to_string();
            }
            if let Some(disabled) = disabled_node_ids.as_ref() {
                for node_id in disabled.iter() {
                    if !state.nodes.contains_key(node_id) {
                        return Err(DomainError::MissingNode {
                            node_id: node_id.clone(),
                        }
                        .into());
                    }
                }
                next.disabled_node_ids = disabled.clone();
            }
            next_domains[existing_idx] = next;
            let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;
            state.reality_domains = next_domains;
            apply_vless_meta_updates(&mut state.endpoints, updates)?;
            Ok(DesiredStateApplyResult::Applied)
        })()),
        DesiredStateCommand::DeleteRealityDomain { domain_id } => Some((|| {
            if !state
                .reality_domains
                .iter()
                .any(|d| d.domain_id == *domain_id)
            {
                return Err(DomainError::RealityDomainNotFound {
                    domain_id: domain_id.clone(),
                }
                .into());
            }
            let mut next_domains: Vec<RealityDomain> = state
                .reality_domains
                .iter()
                .filter(|d| d.domain_id != *domain_id)
                .cloned()
                .collect();
            if next_domains.len() == state.reality_domains.len() {
                return Err(DomainError::RealityDomainNotFound {
                    domain_id: domain_id.clone(),
                }
                .into());
            }
            let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;
            state.reality_domains = std::mem::take(&mut next_domains);
            apply_vless_meta_updates(&mut state.endpoints, updates)?;
            Ok(DesiredStateApplyResult::Applied)
        })()),
        DesiredStateCommand::ReorderRealityDomains { domain_ids } => Some((|| {
            if domain_ids.len() != state.reality_domains.len() {
                return Err(DomainError::RealityDomainsReorderInvalid {
                    reason: format!(
                        "length mismatch: expected {} got {}",
                        state.reality_domains.len(),
                        domain_ids.len()
                    ),
                }
                .into());
            }
            let mut seen = BTreeSet::new();
            for id in domain_ids.iter() {
                if !seen.insert(id.clone()) {
                    return Err(DomainError::RealityDomainsReorderInvalid {
                        reason: format!("duplicate domain_id: {id}"),
                    }
                    .into());
                }
            }
            let mut by_id = BTreeMap::<String, RealityDomain>::new();
            for d in state.reality_domains.iter() {
                by_id.insert(d.domain_id.clone(), d.clone());
            }
            let mut next_domains = Vec::with_capacity(domain_ids.len());
            for id in domain_ids.iter() {
                let Some(domain) = by_id.remove(id) else {
                    return Err(DomainError::RealityDomainsReorderInvalid {
                        reason: format!("unknown domain_id: {id}"),
                    }
                    .into());
                };
                next_domains.push(domain);
            }
            if !by_id.is_empty() {
                return Err(DomainError::RealityDomainsReorderInvalid {
                    reason: "missing some domain_ids in reorder payload".to_string(),
                }
                .into());
            }
            let updates = build_global_vless_meta_updates(&state.endpoints, &next_domains)?;
            state.reality_domains = next_domains;
            apply_vless_meta_updates(&mut state.endpoints, updates)?;
            Ok(DesiredStateApplyResult::Applied)
        })()),
        _ => None,
    }
}

pub(super) fn derive_global_reality_server_names(
    domains: &[RealityDomain],
    node_id: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::<String>::new();
    for domain in domains.iter() {
        if domain.disabled_node_ids.contains(node_id) {
            continue;
        }
        let trimmed = domain.server_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

pub(super) fn build_global_vless_meta_updates(
    endpoints: &BTreeMap<String, Endpoint>,
    domains: &[RealityDomain],
) -> Result<BTreeMap<String, serde_json::Value>, StoreError> {
    let mut out = BTreeMap::<String, serde_json::Value>::new();
    for (endpoint_id, endpoint) in endpoints.iter() {
        if endpoint.kind != EndpointKind::VlessRealityVisionTcp {
            continue;
        }
        let had_mihomo_smux = endpoint.meta.get("mihomo_smux").is_some();
        let mut meta: VlessRealityVisionTcpEndpointMeta =
            serde_json::from_value(endpoint.meta.clone())?;
        if meta.reality.server_names_source != RealityServerNamesSource::Global {
            continue;
        }

        let derived = derive_global_reality_server_names(domains, &endpoint.node_id);
        if derived.is_empty() {
            return Err(DomainError::RealityDomainsWouldBreakEndpoint {
                endpoint_id: endpoint_id.clone(),
                node_id: endpoint.node_id.clone(),
            }
            .into());
        }

        meta.reality.server_names = derived;
        if !meta.managed_default {
            meta.reality.dest = format!("{}:443", meta.reality.server_names[0].trim());
        }
        out.insert(
            endpoint_id.clone(),
            serialize_vless_meta_preserving_smux(meta, had_mihomo_smux)?,
        );
    }
    Ok(out)
}

pub(super) fn serialize_vless_meta_preserving_smux(
    meta: VlessRealityVisionTcpEndpointMeta,
    had_mihomo_smux: bool,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(meta)?;
    if !had_mihomo_smux {
        value
            .as_object_mut()
            .expect("serialized VLESS metadata is an object")
            .remove("mihomo_smux");
    }
    Ok(value)
}

pub(super) fn apply_vless_meta_updates(
    endpoints: &mut BTreeMap<String, Endpoint>,
    updates: BTreeMap<String, serde_json::Value>,
) -> Result<(), StoreError> {
    for (endpoint_id, meta) in updates.into_iter() {
        if let Some(endpoint) = endpoints.get_mut(&endpoint_id) {
            endpoint.meta = meta;
        }
    }
    Ok(())
}
