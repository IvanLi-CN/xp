//! Virtual LAN configuration, projection wire types, peer key helpers, and quota types.

use crate::config::{ClientConfig, Endpoint, TransportConfig};
use anyhow::{Context, Result, bail, ensure};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use xp_proxy_core::vlan_auth::{
    decode_key_b64, encode_key_b64, generate_seed, public_key_from_seed,
};
use xp_proxy_core::vlan_wire::{
    VLAN_DEFAULT_PAYLOAD_MTU, VLAN_MAX_PAYLOAD_MTU, VLAN_MIN_PAYLOAD_MTU, validate_vlan_id,
};

pub const MAX_VLAN_PEER_NAME_CHARS: usize = 64;

/// Read-only quota metadata carried by `/api/sub/{token}/xp-client`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionQuota {
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub usage_included: bool,
    #[serde(default)]
    pub limits: Vec<ProjectionQuotaLimit>,
}

/// Per-node quota ceiling displayed read-only by clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionQuotaLimit {
    pub node_id: String,
    pub quota_limit_bytes: u64,
    pub quota_reset: ProjectedQuotaReset,
}

/// Mirrors the cluster `NodeQuotaReset` wire contract without cross-crate dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum ProjectedQuotaReset {
    Unlimited {
        #[serde(default)]
        tz_offset_minutes: Option<i16>,
    },
    Monthly {
        day_of_month: u8,
        #[serde(default)]
        tz_offset_minutes: Option<i16>,
    },
}

/// Source-NAT mode for Linux / OpenWrt exported physical subnets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VlanSnatMode {
    #[default]
    Masquerade,
    PreserveSource,
}

/// Self exported subnet entry carried in the client projection (no `label` field).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedExportedSubnet {
    pub cidr: String,
    #[serde(default)]
    pub snat_mode: VlanSnatMode,
}

/// Remote exported subnet reachable through another peer in the same Virtual LAN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedRemoteSubnet {
    pub cidr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub peer_id: String,
}

fn default_payload_mtu() -> u16 {
    VLAN_DEFAULT_PAYLOAD_MTU
}

/// One approved Virtual LAN membership entry from `/api/sub/{token}/xp-client`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedVirtualLan {
    pub cluster_id: String,
    pub user_id: String,
    pub vlan_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv4_cidr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv6_cidr: Option<String>,
    pub peer_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv4: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_ipv6: Option<String>,
    pub hub_node_id: String,
    #[serde(default)]
    pub hub_endpoint_ids: Vec<String>,
    #[serde(default)]
    pub exported_subnets: Vec<ProjectedExportedSubnet>,
    #[serde(default)]
    pub remote_subnets: Vec<ProjectedRemoteSubnet>,
    #[serde(default = "default_payload_mtu")]
    pub payload_mtu: u16,
}

/// Local per-Virtual-LAN enablement and per-subnet route mount toggles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VlanMountPrefs {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mounted_subnets: BTreeMap<String, bool>,
}

impl ProjectedVirtualLan {
    /// Resolves `hub_endpoint_ids` in projection order to dialable XHTTP or Hysteria2 entries.
    pub fn dialable_hub_endpoints<'a>(&self, endpoints: &'a [Endpoint]) -> Vec<&'a Endpoint> {
        let mut out = Vec::new();
        for id in &self.hub_endpoint_ids {
            if let Some(endpoint) = endpoints.iter().find(|ep| ep.id == *id)
                && matches!(
                    endpoint.server.transport,
                    TransportConfig::Reality { .. } | TransportConfig::Hysteria2 { .. }
                )
            {
                out.push(endpoint);
            }
        }
        out
    }

    /// Parses the virtual IPv4 address paired with its subnet prefix length.
    pub fn virtual_ipv4_with_prefix(&self) -> Result<Option<(Ipv4Addr, u8)>> {
        match (
            self.virtual_ipv4.as_deref(),
            self.virtual_ipv4_cidr.as_deref(),
        ) {
            (None, None) => Ok(None),
            (Some(ip_str), Some(cidr_str)) => {
                let ip: Ipv4Addr = ip_str
                    .parse()
                    .with_context(|| format!("invalid virtual_ipv4 '{ip_str}'"))?;
                let net: Ipv4Net = cidr_str
                    .parse()
                    .with_context(|| format!("invalid virtual_ipv4_cidr '{cidr_str}'"))?;
                ensure!(
                    net.contains(&ip),
                    "virtual_ipv4 {ip} is outside virtual_ipv4_cidr {net}"
                );
                Ok(Some((ip, net.prefix_len())))
            }
            _ => bail!("virtual_ipv4 and virtual_ipv4_cidr must both be set or both null"),
        }
    }

    /// Parses the virtual IPv6 address paired with its subnet prefix length.
    pub fn virtual_ipv6_with_prefix(&self) -> Result<Option<(Ipv6Addr, u8)>> {
        match (
            self.virtual_ipv6.as_deref(),
            self.virtual_ipv6_cidr.as_deref(),
        ) {
            (None, None) => Ok(None),
            (Some(ip_str), Some(cidr_str)) => {
                let ip: Ipv6Addr = ip_str
                    .parse()
                    .with_context(|| format!("invalid virtual_ipv6 '{ip_str}'"))?;
                let net: Ipv6Net = cidr_str
                    .parse()
                    .with_context(|| format!("invalid virtual_ipv6_cidr '{cidr_str}'"))?;
                ensure!(
                    net.contains(&ip),
                    "virtual_ipv6 {ip} is outside virtual_ipv6_cidr {net}"
                );
                Ok(Some((ip, net.prefix_len())))
            }
            _ => bail!("virtual_ipv6 and virtual_ipv6_cidr must both be set or both null"),
        }
    }
}

impl ClientConfig {
    /// Headless OpenWrt routers auto-enable approved Virtual LANs; terminal shells opt in.
    pub fn vlan_default_enabled(&self) -> bool {
        self.ingress.is_none()
    }

    /// Returns whether the operator currently wants `vlan_id` active locally.
    pub fn vlan_is_enabled(&self, vlan_id: &str) -> bool {
        self.vlan_mounts
            .get(vlan_id)
            .map(|prefs| prefs.enabled)
            .unwrap_or_else(|| self.vlan_default_enabled())
    }

    /// Returns whether a reachable CIDR in `vlan_id` should be mounted into local routes.
    pub fn vlan_subnet_mounted(&self, vlan_id: &str, cidr: &str) -> bool {
        self.vlan_mounts
            .get(vlan_id)
            .and_then(|prefs| prefs.mounted_subnets.get(cidr).copied())
            .unwrap_or_else(|| self.vlan_default_enabled())
    }

    /// Returns whether a Virtual LAN's own virtual device CIDR should be mounted when enabled.
    /// Defaults to `true` on both routers and desktop terminals unless explicitly toggled off.
    pub fn vlan_virtual_cidr_mounted(&self, vlan_id: &str, cidr: &str) -> bool {
        self.vlan_mounts
            .get(vlan_id)
            .and_then(|prefs| prefs.mounted_subnets.get(cidr).copied())
            .unwrap_or(true)
    }

    /// True when at least one enabled Virtual LAN has a dialable Hub endpoint in `endpoints`.
    pub fn has_runnable_virtual_lan(&self) -> bool {
        let Some(vlans) = self
            .projection
            .as_ref()
            .and_then(|proj| proj.virtual_lans.as_deref())
        else {
            return false;
        };
        vlans.iter().any(|vlan| {
            self.vlan_is_enabled(&vlan.vlan_id)
                && !vlan.dialable_hub_endpoints(&self.endpoints).is_empty()
        })
    }
}

/// Ensures `config.vlan_peer_private_key` holds a canonical 32B Ed25519 seed and returns it.
pub fn ensure_vlan_peer_key(config: &mut ClientConfig) -> Result<[u8; 32]> {
    if let Some(raw) = config.vlan_peer_private_key.as_deref() {
        return decode_key_b64(raw)
            .map_err(|err| anyhow::anyhow!("invalid vlan_peer_private_key: {err}"));
    }
    let seed = generate_seed().map_err(|err| anyhow::anyhow!("generate vlan peer key: {err}"))?;
    config.vlan_peer_private_key = Some(encode_key_b64(&seed));
    Ok(seed)
}

/// Normalizes an optional display label for `X-XP-Client-Peer-Name`.
pub fn normalize_peer_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_VLAN_PEER_NAME_CHARS).collect())
}

/// Builds the Virtual LAN identity headers attached to projection pulls.
pub fn vlan_pull_headers(
    seed: &[u8; 32],
    peer_name: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let pubkey =
        public_key_from_seed(seed).map_err(|err| anyhow::anyhow!("derive vlan pubkey: {err}"))?;
    let mut headers = vec![("x-xp-client-peer-key".to_owned(), encode_key_b64(&pubkey))];
    if let Some(name) = normalize_peer_name(peer_name) {
        headers.push(("x-xp-client-peer-name".to_owned(), name));
    }
    Ok(headers)
}

/// Enforces the platform rule prohibiting physical subnet export on macOS.
pub fn ensure_subnet_export_allowed(exported: &[ProjectedExportedSubnet]) -> Result<()> {
    ensure_subnet_export_allowed_for(cfg!(target_os = "linux"), exported)
}

/// Testable form of [`ensure_subnet_export_allowed`].
pub fn ensure_subnet_export_allowed_for(
    allow_subnet_export: bool,
    exported: &[ProjectedExportedSubnet],
) -> Result<()> {
    if !allow_subnet_export && !exported.is_empty() {
        bail!("physical subnet export is not supported on this platform");
    }
    Ok(())
}

/// Validates Virtual LAN key material, peer label, and projected topology entries.
pub fn validate_vlan_config(config: &ClientConfig) -> Result<()> {
    if let Some(raw) = config.vlan_peer_private_key.as_deref() {
        decode_key_b64(raw)
            .map_err(|err| anyhow::anyhow!("vlan_peer_private_key invalid: {err}"))?;
    }
    if let Some(name) = config.vlan_peer_name.as_deref() {
        ensure!(
            name.trim().chars().count() <= MAX_VLAN_PEER_NAME_CHARS,
            "vlan_peer_name exceeds {MAX_VLAN_PEER_NAME_CHARS} characters"
        );
    }
    if let Some(vlans) = config
        .projection
        .as_ref()
        .and_then(|proj| proj.virtual_lans.as_deref())
    {
        for vlan in vlans {
            validate_projected_vlan(vlan)?;
        }
    }
    Ok(())
}

/// Validates one projected Virtual LAN entry.
pub fn validate_projected_vlan(vlan: &ProjectedVirtualLan) -> Result<()> {
    validate_vlan_id(&vlan.vlan_id).map_err(|err| anyhow::anyhow!("virtual_lan: {err}"))?;
    ensure!(
        !vlan.cluster_id.trim().is_empty(),
        "virtual_lan {}: cluster_id is empty",
        vlan.vlan_id
    );
    ensure!(
        !vlan.user_id.trim().is_empty(),
        "virtual_lan {}: user_id is empty",
        vlan.vlan_id
    );
    ensure!(
        !vlan.peer_id.trim().is_empty(),
        "virtual_lan {}: peer_id is empty",
        vlan.vlan_id
    );
    ensure!(
        !vlan.hub_node_id.trim().is_empty(),
        "virtual_lan {}: hub_node_id is empty",
        vlan.vlan_id
    );
    ensure!(
        (VLAN_MIN_PAYLOAD_MTU..=VLAN_MAX_PAYLOAD_MTU).contains(&vlan.payload_mtu),
        "virtual_lan {}: payload_mtu {} is outside {VLAN_MIN_PAYLOAD_MTU}..={VLAN_MAX_PAYLOAD_MTU}",
        vlan.vlan_id,
        vlan.payload_mtu
    );
    let v4 = vlan
        .virtual_ipv4_with_prefix()
        .with_context(|| format!("virtual_lan {}", vlan.vlan_id))?;
    let v6 = vlan
        .virtual_ipv6_with_prefix()
        .with_context(|| format!("virtual_lan {}", vlan.vlan_id))?;
    ensure!(
        v4.is_some() || v6.is_some(),
        "virtual_lan {}: at least one of virtual_ipv4 or virtual_ipv6 is required",
        vlan.vlan_id
    );
    for exported in &vlan.exported_subnets {
        let _: IpNet = exported.cidr.parse().with_context(|| {
            format!(
                "virtual_lan {}: invalid exported subnet '{}'",
                vlan.vlan_id, exported.cidr
            )
        })?;
    }
    for remote in &vlan.remote_subnets {
        let _: IpNet = remote.cidr.parse().with_context(|| {
            format!(
                "virtual_lan {}: invalid remote subnet '{}'",
                vlan.vlan_id, remote.cidr
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DnsConfig, LimitsConfig, ProjectionState, TunConfig};
    use crate::daemon_util::{redact, reject_redacted};
    use crate::profile::ResourceProfile;
    use crate::routing::{RoutingConfig, RoutingMode};
    use crate::subscription::import_projection;

    fn base_config() -> ClientConfig {
        ClientConfig {
            schema_version: 1,
            wan_iface: None,
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 64,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                cache_max_size: 64,
                ..DnsConfig::default()
            },
            sniffer: Default::default(),
            diagnostics: Default::default(),
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            projection: None,
            reality_private_key: None,
            vlan_peer_private_key: None,
            vlan_peer_name: None,
            vlan_mounts: BTreeMap::new(),
            ingress: None,
            routing: RoutingConfig::default(),
        }
    }

    #[test]
    fn projection_fixtures_preserve_legacy_and_parse_vlan_strictly() {
        let legacy_json =
            include_str!("../../../docs/specs/managed-client/fixtures/projection-v1.json");
        let legacy = import_projection(legacy_json, "client-key").expect("legacy fixture");
        assert!(
            legacy.policy.expect("policy").virtual_lans.is_none(),
            "legacy fixture without peer key must yield virtual_lans = None"
        );

        let vlan_json =
            include_str!("../../../docs/specs/managed-client/fixtures/projection-v1-vlan.json");
        let vlan_report = import_projection(vlan_json, "client-key").expect("vlan fixture");
        let vlans = vlan_report
            .policy
            .expect("policy")
            .virtual_lans
            .expect("virtual_lans present");
        assert_eq!(vlans.len(), 1);
        assert_eq!(vlans[0].vlan_id, "vlan-home");
        assert_eq!(vlans[0].exported_subnets.len(), 1);
        assert_eq!(vlans[0].exported_subnets[0].cidr, "192.168.31.0/24");
        assert_eq!(
            vlans[0].exported_subnets[0].snat_mode,
            VlanSnatMode::Masquerade
        );
        validate_projected_vlan(&vlans[0]).expect("fixture vlan valid");

        // Self exported_subnets must reject an unexpected `label` field.
        let bad_exported = serde_json::json!({
            "cidr": "192.168.31.0/24",
            "label": "home",
            "snat_mode": "masquerade"
        });
        assert!(serde_json::from_value::<ProjectedExportedSubnet>(bad_exported).is_err());
    }

    #[test]
    fn core_can_run_keeps_core_alive_only_for_runnable_enabled_vlan() {
        let mut cfg = base_config();
        let seed = ensure_vlan_peer_key(&mut cfg).expect("generate key");
        let headers = vlan_pull_headers(&seed, Some("  openwrt-home  ")).expect("headers");
        assert_eq!(headers[0].0, "x-xp-client-peer-key");
        assert_eq!(headers[0].1.len(), 43);
        assert_eq!(
            headers[1],
            ("x-xp-client-peer-name".into(), "openwrt-home".into())
        );

        let ep = Endpoint {
            id: "ep-hy2".into(),
            name: "hy2".into(),
            node_id: Some("node-hk-1".into()),
            node_name: None,
            region: None,
            server: crate::config::ServerConfig {
                dialer_proxy: None,
                address: "198.51.100.1:8443".into(),
                transport: TransportConfig::Hysteria2 {
                    server_name: "edge.example.com".into(),
                    auth: "u:p".into(),
                    cert_pin_sha256: None,
                    obfs_password: None,
                    allow_insecure: false,
                },
            },
        };
        let vlan = ProjectedVirtualLan {
            cluster_id: "c1".into(),
            user_id: "u1".into(),
            vlan_id: "vlan-home".into(),
            name: "Home".into(),
            virtual_ipv4_cidr: Some("100.64.10.0/24".into()),
            virtual_ipv6_cidr: None,
            peer_id: "p1".into(),
            virtual_ipv4: Some("100.64.10.2".into()),
            virtual_ipv6: None,
            hub_node_id: "node-hk-1".into(),
            hub_endpoint_ids: vec!["ep-hy2".into()],
            exported_subnets: Vec::new(),
            remote_subnets: Vec::new(),
            payload_mtu: 1380,
        };
        cfg.routing.mode = RoutingMode::Rule;
        cfg.endpoints = vec![ep];
        cfg.selected.clear();
        cfg.projection = Some(ProjectionState {
            generation: "g1".into(),
            interval_secs: None,
            preferred_selected: String::new(),
            quota: None,
            virtual_lans: Some(vec![vlan.clone()]),
        });
        assert!(cfg.core_can_run_with(ResourceProfile::Soft));

        // Empty hub_endpoint_ids must NOT keep the core running on its own.
        let mut empty_hub = cfg.clone();
        empty_hub.endpoints.clear();
        empty_hub.projection.as_mut().unwrap().virtual_lans = Some(vec![ProjectedVirtualLan {
            hub_endpoint_ids: Vec::new(),
            ..vlan
        }]);
        assert!(!empty_hub.core_can_run_with(ResourceProfile::Soft));
    }

    #[test]
    fn redact_and_reject_redacted_cover_vlan_peer_private_key() {
        let mut cfg = base_config();
        ensure_vlan_peer_key(&mut cfg).expect("key");
        let mut value = serde_json::to_value(&cfg).expect("json");
        redact(&mut value);
        assert_eq!(value["vlan_peer_private_key"], "***");
        assert!(reject_redacted(&value).is_err());
    }
}
