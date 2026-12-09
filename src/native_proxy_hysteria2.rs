//! Snapshot construction for Hysteria2 listeners.
//!
//! Ownership stays in [`crate::native_proxy_supervisor::is_native_endpoint`]; this
//! module turns one already-owned endpoint into a listener and rejects metadata that
//! would publish an unserviceable certificate or masquerade target.

use std::{
    fs,
    path::{Path, PathBuf},
};

use xp_proxy_core::{
    Hysteria2BandwidthSnapshot, Hysteria2CongestionSnapshot, Hysteria2HopRangeSnapshot,
    Hysteria2MasqueradeSnapshot, ListenerSnapshot,
};

use crate::protocol::{Hysteria2EndpointMeta, Hysteria2MasqueradeMode, Hysteria2TlsMode};

/// Shared certificate directory readable by the `xp-proxy` service user.
pub(crate) const TLS_ROOT: &str = "/var/lib/xp-proxy/tls/hysteria2";

pub(crate) fn build_listener(
    endpoint: &crate::domain::Endpoint,
) -> anyhow::Result<ListenerSnapshot> {
    let meta: Hysteria2EndpointMeta =
        serde_json::from_value(endpoint.meta.clone()).map_err(|error| {
            anyhow::anyhow!(
                "hysteria2 endpoint {} has invalid metadata: {error}",
                endpoint.endpoint_id
            )
        })?;
    if meta.tls_mode == Hysteria2TlsMode::SelfSigned {
        anyhow::bail!(
            "hysteria2 endpoint {} uses unsupported self-signed certificates",
            endpoint.endpoint_id
        );
    }
    let directory = format!("{TLS_ROOT}/{}", endpoint.endpoint_id);
    let bandwidth = meta
        .bandwidth
        .as_ref()
        .map(|bandwidth| Hysteria2BandwidthSnapshot {
            up_mbps: bandwidth.up_mbps,
            down_mbps: bandwidth.down_mbps,
        });
    let congestion = if bandwidth.is_some() {
        Hysteria2CongestionSnapshot::Brutal
    } else {
        Hysteria2CongestionSnapshot::Bbr
    };
    let masquerade = match meta.masquerade.mode {
        Hysteria2MasqueradeMode::Proxy => {
            if meta.masquerade.target.trim().is_empty() {
                Hysteria2MasqueradeSnapshot::NotFound
            } else {
                Hysteria2MasqueradeSnapshot::Proxy {
                    url: meta.masquerade.target.clone(),
                }
            }
        }
        Hysteria2MasqueradeMode::File => Hysteria2MasqueradeSnapshot::File {
            dir: meta.masquerade.target.clone(),
        },
        Hysteria2MasqueradeMode::String => Hysteria2MasqueradeSnapshot::String {
            content: meta.masquerade.target.clone(),
            status: meta.masquerade.status,
        },
        Hysteria2MasqueradeMode::NotFound => Hysteria2MasqueradeSnapshot::NotFound,
    };
    let hop_range = meta.ports.map(|ports| Hysteria2HopRangeSnapshot {
        start: ports.start,
        end: ports.end,
    });
    Ok(ListenerSnapshot::Hysteria2 {
        bind: format!("0.0.0.0:{}", endpoint.port),
        endpoint_id: endpoint.endpoint_id.clone(),
        cert_path: format!("{directory}/cert.pem"),
        key_path: format!("{directory}/key.pem"),
        cert_pin_sha256: meta.cert_pin_sha256,
        obfs_password: meta.obfs_password,
        bandwidth,
        congestion,
        masquerade,
        hop_range,
        udp_enabled: true,
        quic: Default::default(),
    })
}

/// Copies the node's managed canary certificate into the endpoint directory.
///
/// A missing canary certificate is an endpoint-local failure: the caller logs it and
/// keeps the rest of the native snapshot, so VLESS/SS2022 service is not gated by a
/// degraded Hysteria2 endpoint.
pub(crate) fn provision_managed_certificate(
    endpoint: &crate::domain::Endpoint,
) -> anyhow::Result<()> {
    let meta: Hysteria2EndpointMeta =
        serde_json::from_value(endpoint.meta.clone()).map_err(|error| {
            anyhow::anyhow!(
                "hysteria2 endpoint {} has invalid metadata: {error}",
                endpoint.endpoint_id
            )
        })?;
    if meta.tls_mode != Hysteria2TlsMode::Managed {
        anyhow::bail!("hysteria2 endpoint {} is not managed", endpoint.endpoint_id);
    }
    let data_dir = std::env::var_os("XP_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/xp/data"));
    let source = data_dir.join("vless-https-canary");
    let cert = fs::read(source.join("cert.pem")).map_err(|error| {
        anyhow::anyhow!(
            "read managed canary certificate {}: {error}",
            source.join("cert.pem").display()
        )
    })?;
    let key = fs::read(source.join("key.pem")).map_err(|error| {
        anyhow::anyhow!(
            "read managed canary key {}: {error}",
            source.join("key.pem").display()
        )
    })?;
    let directory = Path::new(TLS_ROOT).join(&endpoint.endpoint_id);
    fs::create_dir_all(&directory)?;
    set_directory_permissions(&directory)?;
    let cert_path = directory.join("cert.pem");
    let key_path = directory.join("key.pem");
    crate::vless_https_canary::write_atomic(&cert_path, &cert)?;
    crate::vless_https_canary::write_atomic(&key_path, &key)?;
    set_file_permissions(&cert_path)?;
    set_file_permissions(&key_path)?;
    Ok(())
}

#[cfg(unix)]
fn set_directory_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o2770))
}

#[cfg(not(unix))]
fn set_directory_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o640))
}

#[cfg(not(unix))]
fn set_file_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(meta: serde_json::Value) -> crate::domain::Endpoint {
        crate::domain::Endpoint {
            endpoint_id: xp_test_fixtures::primary_endpoint_id().into(),
            node_id: xp_test_fixtures::primary_node_id().into(),
            tag: xp_test_fixtures::primary_endpoint_tag().into(),
            kind: crate::domain::EndpointKind::Hysteria2,
            port: 8443,
            meta,
        }
    }

    #[test]
    fn builds_a_managed_listener_with_defaults() {
        let listener = build_listener(&endpoint(serde_json::json!({
            "tls_mode": "managed",
            "obfs_password": "obfs-secret",
            "hop_interval_secs": 30
        })))
        .expect("build");
        let ListenerSnapshot::Hysteria2 {
            bind,
            cert_path,
            key_path,
            obfs_password,
            congestion,
            masquerade,
            hop_range,
            udp_enabled,
            ..
        } = listener
        else {
            panic!("expected hysteria2 listener");
        };
        assert_eq!(bind, "0.0.0.0:8443");
        assert!(cert_path.ends_with("/cert.pem"));
        assert!(key_path.ends_with("/key.pem"));
        assert_eq!(obfs_password.as_deref(), Some("obfs-secret"));
        assert_eq!(congestion, Hysteria2CongestionSnapshot::Bbr);
        assert_eq!(masquerade, Hysteria2MasqueradeSnapshot::NotFound);
        assert!(hop_range.is_none());
        assert!(udp_enabled);
    }

    #[test]
    fn bandwidth_switches_to_brutal_and_carries_the_range() {
        let listener = build_listener(&endpoint(serde_json::json!({
            "tls_mode": "managed",
            "bandwidth": { "up_mbps": 100, "down_mbps": 50 },
            "ports": { "start": 20000, "end": 20100 }
        })))
        .expect("build");
        let ListenerSnapshot::Hysteria2 {
            bandwidth,
            congestion,
            hop_range,
            ..
        } = listener
        else {
            panic!("expected hysteria2 listener");
        };
        assert_eq!(
            bandwidth,
            Some(Hysteria2BandwidthSnapshot {
                up_mbps: 100,
                down_mbps: 50
            })
        );
        assert_eq!(congestion, Hysteria2CongestionSnapshot::Brutal);
        assert_eq!(
            hop_range,
            Some(Hysteria2HopRangeSnapshot {
                start: 20000,
                end: 20100
            })
        );
    }
}
