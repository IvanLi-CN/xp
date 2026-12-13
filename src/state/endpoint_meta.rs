use base64::Engine as _;
use rand::RngCore as _;
use serde::Deserialize;

use super::StoreError;
use crate::{
    domain::EndpointKind,
    protocol::{
        Hysteria2BandwidthConfig, Hysteria2EndpointMeta, Hysteria2MasqueradeConfig,
        Hysteria2PortRange, Hysteria2TlsMode, MihomoSmuxConfig, MihomoXmuxConfig, RealityKeys,
        SS2022_METHOD_2022_BLAKE3_AES_128_GCM, Ss2022EndpointMeta, VlessRealityTransport,
        VlessRealityVisionTcpEndpointMeta, generate_reality_keypair, generate_short_id_16hex,
        generate_ss2022_psk_b64,
    },
};

#[derive(Debug, Deserialize)]
struct VlessRealityEndpointMetaInput {
    reality: crate::protocol::RealityConfig,
    #[serde(default)]
    canary_upstream: Option<crate::protocol::CanaryUpstreamConfig>,
    #[serde(default)]
    accepted_authorities: Vec<String>,
    #[serde(default)]
    mihomo_smux: MihomoSmuxConfig,
    #[serde(default)]
    mihomo_xmux: Option<MihomoXmuxConfig>,
    #[serde(default = "default_new_vless_transport")]
    transport: VlessRealityTransport,
}

fn default_new_vless_transport() -> VlessRealityTransport {
    VlessRealityTransport::Xhttp
}

#[derive(Debug, Deserialize)]
struct Ss2022EndpointMetaInput {
    #[serde(default)]
    mihomo_smux: MihomoSmuxConfig,
}

#[derive(Debug, Deserialize)]
struct Hysteria2EndpointMetaInput {
    #[serde(default)]
    tls_mode: Hysteria2TlsMode,
    #[serde(default)]
    cert_pin_sha256: Option<String>,
    #[serde(default)]
    cert_pem: Option<String>,
    #[serde(default)]
    advertise_host: Option<String>,
    #[serde(default = "default_true")]
    obfs_enabled: bool,
    #[serde(default)]
    bandwidth: Option<Hysteria2BandwidthConfig>,
    #[serde(default)]
    masquerade: Option<Hysteria2MasqueradeConfig>,
    #[serde(default)]
    ports: Option<Hysteria2PortRange>,
    #[serde(default = "default_hysteria2_hop_interval")]
    hop_interval_secs: u16,
}

fn default_true() -> bool {
    true
}

fn default_hysteria2_hop_interval() -> u16 {
    30
}

pub(super) fn build_endpoint_meta(
    kind: &EndpointKind,
    meta_input: serde_json::Value,
) -> Result<serde_json::Value, StoreError> {
    let mut rng = rand::rngs::OsRng;

    match kind {
        EndpointKind::VlessRealityVisionTcp => {
            let input: VlessRealityEndpointMetaInput = serde_json::from_value(meta_input)?;
            let keypair = generate_reality_keypair(&mut rng);
            let short_id = generate_short_id_16hex(&mut rng);
            let meta = VlessRealityVisionTcpEndpointMeta {
                reality: input.reality,
                reality_keys: RealityKeys {
                    private_key: keypair.private_key,
                    public_key: keypair.public_key,
                },
                short_ids: vec![short_id.clone()],
                active_short_id: short_id,
                canary_upstream: input.canary_upstream,
                accepted_authorities: input.accepted_authorities,
                mihomo_xmux: input.mihomo_xmux,
                mihomo_smux: input.mihomo_smux,
                transport: input.transport,
                managed_default: false,
            };
            let mut value = serde_json::to_value(meta)?;
            value["ingress_owner"] = serde_json::json!("xray");
            Ok(value)
        }
        EndpointKind::Ss2022_2022Blake3Aes128Gcm => {
            let input: Ss2022EndpointMetaInput = serde_json::from_value(meta_input)?;
            let server_psk_b64 = generate_ss2022_psk_b64(&mut rng);
            Ok(serde_json::to_value(Ss2022EndpointMeta {
                method: SS2022_METHOD_2022_BLAKE3_AES_128_GCM.to_string(),
                server_psk_b64,
                mihomo_smux: input.mihomo_smux,
                managed_default: false,
            })?)
        }
        EndpointKind::Hysteria2 => {
            let input: Hysteria2EndpointMetaInput = serde_json::from_value(meta_input)?;
            if let Some(ports) = input.ports
                && (ports.start > ports.end
                    || ports.start < 1024
                    || ports.end - ports.start >= xp_proxy_core::control::HYSTERIA2_MAX_HOP_PORTS)
            {
                return Err(StoreError::InvalidHysteria2Meta {
                    message: "port range is invalid".to_string(),
                });
            }
            if input.hop_interval_secs < 5 {
                return Err(StoreError::InvalidHysteria2Meta {
                    message: "hop interval must be at least 5 seconds".to_string(),
                });
            }
            let obfs_password = if input.obfs_enabled {
                let mut bytes = [0u8; 32];
                rng.fill_bytes(&mut bytes);
                Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
            } else {
                None
            };
            let advertise_host = input
                .advertise_host
                .as_deref()
                .map(crate::protocol::normalize_hysteria2_advertise_host)
                .transpose()
                .map_err(|message| StoreError::InvalidHysteria2Meta {
                    message: message.to_string(),
                })?
                .flatten();
            let (cert_pin_sha256, cert_pem) = if input.tls_mode == Hysteria2TlsMode::SelfSigned {
                let pin = input
                    .cert_pin_sha256
                    .filter(|pin| !pin.is_empty())
                    .ok_or_else(|| StoreError::InvalidHysteria2Meta {
                        message: "self-signed certificate pin is required".to_string(),
                    })?;
                let cert = input
                    .cert_pem
                    .filter(|cert| !cert.is_empty())
                    .ok_or_else(|| StoreError::InvalidHysteria2Meta {
                        message: "self-signed certificate is required".to_string(),
                    })?;
                (Some(pin), Some(cert))
            } else {
                (None, None)
            };
            Ok(serde_json::to_value(Hysteria2EndpointMeta {
                tls_mode: input.tls_mode,
                cert_pin_sha256,
                cert_pem,
                advertise_host,
                obfs_password,
                bandwidth: input.bandwidth,
                masquerade: input.masquerade.unwrap_or_default(),
                ports: input.ports,
                hop_interval_secs: input.hop_interval_secs,
            })?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteria2_meta_defaults_to_managed_salamander_and_brutal_free() {
        let value = build_endpoint_meta(
            &EndpointKind::Hysteria2,
            serde_json::json!({ "obfs_enabled": true }),
        )
        .expect("build");
        let meta: crate::protocol::Hysteria2EndpointMeta =
            serde_json::from_value(value).expect("parse");
        assert_eq!(meta.tls_mode, crate::protocol::Hysteria2TlsMode::Managed);
        assert!(meta.obfs_password.is_some());
        assert!(meta.bandwidth.is_none());
        assert!(meta.ports.is_none());
        assert_eq!(meta.hop_interval_secs, 30);
    }

    #[test]
    fn hysteria2_meta_carries_explicit_bandwidth_and_range() {
        let value = build_endpoint_meta(
            &EndpointKind::Hysteria2,
            serde_json::json!({
                "tls_mode": "self_signed",
                "cert_pin_sha256": "a".repeat(64),
                "cert_pem": "-----BEGIN CERTIFICATE-----\n",
                "obfs_enabled": false,
                "bandwidth": { "up_mbps": 100, "down_mbps": 50 },
                "ports": { "start": 20000, "end": 20100 },
                "hop_interval_secs": 60
            }),
        )
        .expect("build");
        let meta: crate::protocol::Hysteria2EndpointMeta =
            serde_json::from_value(value).expect("parse");
        assert_eq!(meta.tls_mode, crate::protocol::Hysteria2TlsMode::SelfSigned);
        assert!(meta.cert_pin_sha256.is_some());
        assert!(meta.cert_pem.is_some());
        assert!(meta.obfs_password.is_none());
        assert_eq!(meta.bandwidth.expect("bandwidth").up_mbps, 100);
        assert_eq!(meta.ports.expect("ports").end, 20100);
        assert_eq!(meta.hop_interval_secs, 60);
    }

    #[test]
    fn hysteria2_meta_rejects_invalid_range_and_hop_interval() {
        assert!(matches!(
            build_endpoint_meta(
                &EndpointKind::Hysteria2,
                serde_json::json!({ "ports": { "start": 20100, "end": 20000 } }),
            ),
            Err(StoreError::InvalidHysteria2Meta { .. })
        ));
        assert!(matches!(
            build_endpoint_meta(
                &EndpointKind::Hysteria2,
                serde_json::json!({ "hop_interval_secs": 1 }),
            ),
            Err(StoreError::InvalidHysteria2Meta { .. })
        ));
    }

    #[test]
    fn hysteria2_meta_normalizes_advertise_host() {
        let value = build_endpoint_meta(
            &EndpointKind::Hysteria2,
            serde_json::json!({ "advertise_host": "[2001:db8::1]" }),
        )
        .expect("build");
        let meta: crate::protocol::Hysteria2EndpointMeta =
            serde_json::from_value(value).expect("parse");
        assert_eq!(meta.advertise_host.as_deref(), Some("2001:db8::1"));

        assert!(matches!(
            build_endpoint_meta(
                &EndpointKind::Hysteria2,
                serde_json::json!({ "advertise_host": "bad host" }),
            ),
            Err(StoreError::InvalidHysteria2Meta { .. })
        ));
    }
}
